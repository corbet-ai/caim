//! `match_first`: the same decision as the full walk, for no more questions than it takes.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use cai_m::{
    Catalog, Decision, Offer, Order, OrderType, PriceLimit, Site, Zone, match_first,
    match_order_excluding_access, match_target,
};
use caio::{ObservationStatus, PoolObservation};
use cais::Ledger;

const NOW: u64 = 1_800_000_000;
const TIERS: [&str; 3] = ["low", "middle", "high"];
/// The candidates in declared order: two on each tier, each an account with a pool of its own.
const ACCOUNTS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

fn write_catalogue(root: &Path) {
    let (v, a, kinds) = (root.join("v"), root.join("a"), root.join("p/kinds"));
    for dir in [&v, &a, &kinds] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(
        v.join("acme.toml"),
        r#"
title = "Acme (synthetic)"
[[access]]
id = "acme-cli"
path = "h"
output = "text"
timeout_secs = 600
argv = ["acme", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "acme-1"
maker = "acme"
access = ["acme-cli"]
"#,
    )
    .unwrap();
    for account in ACCOUNTS {
        std::fs::write(
            a.join(format!("{account}.toml")),
            format!(
                r#"
title = "Account {account} (synthetic)"
vendor = "acme"
form = "free"
zones = ["public"]
enabled_access = ["acme-cli"]
[[pools]]
id = "{account}/plan"
unit = "percent"
capacity = 100.0
"#
            ),
        )
        .unwrap();
    }
    let tiers: String = TIERS
        .iter()
        .zip(ACCOUNTS.chunks(2))
        .map(|(tier, accounts)| {
            let candidates: String = accounts
                .iter()
                .map(|a| format!("[[tiers.candidates]]\naccount = \"{a}\"\nmodel = \"acme-1\"\n"))
                .collect();
            format!("[[tiers]]\nid = \"{tier}\"\n[tiers.settings]\n{candidates}")
        })
        .collect();
    std::fs::write(
        kinds.join("planning.toml"),
        format!("kind = \"planning\"\ndefault_tier = \"middle\"\n{tiers}"),
    )
    .unwrap();
    std::fs::write(
        root.join("p/order.toml"),
        format!("account_order = {ACCOUNTS:?}\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("p/kinds.toml"),
        r#"
[[kind]]
id = "planning"
label = "Planning"
shape = "generate"
modalities_in = ["text"]
modalities_out = ["text"]
origin = "ours"
why = "test vocabulary"
"#,
    )
    .unwrap();
}

struct Fixture {
    dir: tempfile::TempDir,
    catalog: Catalog,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    write_catalogue(dir.path());
    let at = |name: &str| dir.path().join(name);
    let catalog = Catalog::load(&at("v"), &at("a"), &at("p")).unwrap();
    Fixture { dir, catalog }
}

impl Fixture {
    fn ledger(&self) -> Ledger {
        Ledger::new(self.dir.path().join("state"))
    }
}

fn order(order_type: OrderType, deadline: Option<&str>) -> Order {
    Order {
        kind: "planning".into(),
        tier: None,
        order_type,
        deadline: deadline.map(str::to_owned),
        zone: Zone::Public,
        price_limit: PriceLimit::Any,
        tools: false,
        min_context_tokens: None,
        inputs: Vec::new(),
        exclude_makers: vec![],
        not_maker: None,
        runnable_only: true,
        units: 1.0,
        holder: "test".into(),
    }
}

/// What a pool shows: enough left, nothing left until a time, or nothing readable at all.
#[derive(Clone, Copy)]
enum State {
    Full,
    Empty,
    Unread,
}

fn reading(account: &str, state: State) -> Option<PoolObservation> {
    let left = match state {
        State::Full => 90.0,
        State::Empty => 0.0,
        State::Unread => return None,
    };
    Some(PoolObservation {
        account: account.to_owned(),
        vendor: "acme".into(),
        pool: format!("{account}/plan"),
        unit: "percent".into(),
        capacity: 100.0,
        protected_reserve: 0.0,
        left: Some(left),
        resets_at: Some(caio::time::format_rfc3339(NOW + 3600)),
        observed_at: caio::time::format_rfc3339(NOW),
        age_secs: 0,
        source: "test".into(),
        status: ObservationStatus::Ok,
        windows: vec![],
        error: None,
    })
}

/// A place that notes what it is asked.
#[derive(Default)]
struct Noted {
    readings: Vec<PoolObservation>,
    /// Account -> why its offers cannot be used here.
    refused: HashMap<&'static str, &'static str>,
    asked_about: Vec<String>,
    read: Vec<String>,
}

impl Site for Noted {
    fn refuses(&mut self, offer: &Offer) -> Option<String> {
        self.asked_about.push(offer.account.clone());
        let why = self.refused.get(offer.account.as_str())?;
        Some((*why).to_owned())
    }

    fn readings(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>> {
        self.read.extend(pools.iter().cloned());
        let wanted = |o: &&PoolObservation| pools.contains(&o.pool);
        Ok(self.readings.iter().filter(wanted).cloned().collect())
    }
}

/// Every state of every pool, for each type of order: whoever ends at the first offer decides as
/// whoever looks at all of them.
#[test]
fn decides_as_the_full_walk_in_every_state_of_the_pools() {
    let fx = fixture();
    let ledger = fx.ledger();
    let in_time = caio::time::format_rfc3339(NOW + 7200);
    let too_late = caio::time::format_rfc3339(NOW + 600);
    let orders = [
        order(OrderType::NowAnyTier, None),
        order(OrderType::ThisTierWait, None),
        order(OrderType::DeadlineThenUpgrade, Some(&in_time)),
        order(OrderType::DeadlineThenUpgrade, Some(&too_late)),
    ];
    let states = [State::Full, State::Empty, State::Unread];
    let mut seen: HashMap<&str, u32> = HashMap::new();
    for number in 0..3_usize.pow(6) {
        let readings: Vec<PoolObservation> = ACCOUNTS
            .iter()
            .enumerate()
            .filter_map(|(i, a)| reading(a, states[number / 3_usize.pow(i as u32) % 3]))
            .collect();
        for order in &orders {
            let full =
                match_order_excluding_access(&fx.catalog, order, &readings, &ledger, NOW, &[], &[])
                    .unwrap();
            let mut site = Noted {
                readings: readings.clone(),
                ..Noted::default()
            };
            let first =
                match_first(&fx.catalog, order, &mut site, &ledger, &|| NOW, &[], &[]).unwrap();
            let at = format!("{number} {}", order.order_type);
            assert_eq!(first.decision, full.decision, "{at}");
            assert_eq!(first.chosen_offer, full.chosen_offer, "{at}");
            assert_eq!(first.planned_slots, full.planned_slots, "{at}");
            assert!(first.eligible_offers.len() <= 1, "{at}");
            *seen
                .entry(match full.decision {
                    Decision::Take { .. } => "take",
                    Decision::Upgrade { .. } => "other tier",
                    Decision::Wait { .. } => "wait",
                    Decision::NoEligible { .. } => "none",
                })
                .or_default() += 1;
        }
    }
    // The comparison is worth something only if every decision came up.
    assert_eq!(seen.len(), 4, "{seen:?}");
}

/// A reading costs time, so nothing is read for a candidate the walk never comes to, and nothing
/// for one that cannot be used here.
#[test]
fn asks_only_as_far_as_it_has_to() {
    let fx = fixture();
    let all_full: Vec<PoolObservation> = ACCOUNTS
        .iter()
        .filter_map(|a| reading(a, State::Full))
        .collect();
    let now = order(OrderType::NowAnyTier, None);

    let mut site = Noted {
        readings: all_full.clone(),
        ..Noted::default()
    };
    let plan = match_first(
        &fx.catalog,
        &now,
        &mut site,
        &fx.ledger(),
        &|| NOW,
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(plan.chosen_offer.unwrap().account, "c");
    assert_eq!(site.asked_about, ["c"]);
    assert_eq!(site.read, ["c/plan"]);

    let mut site = Noted {
        readings: all_full,
        refused: HashMap::from([("c", "its launcher acme was not found")]),
        ..Noted::default()
    };
    let plan = match_first(
        &fx.catalog,
        &now,
        &mut site,
        &fx.ledger(),
        &|| NOW,
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(plan.chosen_offer.unwrap().account, "d");
    assert_eq!(site.read, ["d/plan"], "nothing is read for the refused one");
    let passed_over: Vec<(&str, &str)> = plan
        .skipped
        .iter()
        .map(|s| (s.account.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(passed_over, [("c", "its launcher acme was not found")]);
}

/// Refused everywhere: no offer, no waiting, and each one says why.
#[test]
fn an_order_nobody_here_can_start_has_no_offer() {
    let fx = fixture();
    let refused: HashMap<&str, &str> = ACCOUNTS.iter().map(|a| (*a, "not here")).collect();
    for order_type in [
        OrderType::NowAnyTier,
        OrderType::ThisTierWait,
        OrderType::DeadlineThenUpgrade,
    ] {
        let mut site = Noted {
            refused: refused.clone(),
            ..Noted::default()
        };
        let order = order(order_type, None);
        let plan = match_first(
            &fx.catalog,
            &order,
            &mut site,
            &fx.ledger(),
            &|| NOW,
            &[],
            &[],
        )
        .unwrap();
        assert!(
            matches!(plan.decision, Decision::NoEligible { .. }),
            "{order_type}: {:?}",
            plan.decision
        );
        assert!(site.read.is_empty(), "{order_type}: {:?}", site.read);
        assert!(plan.skipped.iter().all(|s| s.reason == "not here"));
        assert_eq!(plan.skipped.len(), site.asked_about.len());
    }
}

/// A target named by the caller gets the same questions, for its own pools only.
#[test]
fn a_named_target_is_asked_about_like_any_other() {
    let fx = fixture();
    let ledger = fx.ledger();
    let now = order(OrderType::ThisTierWait, None);
    let mut site = Noted {
        readings: ACCOUNTS
            .iter()
            .filter_map(|a| reading(a, State::Full))
            .collect(),
        refused: HashMap::from([("b", "not here")]),
        ..Noted::default()
    };
    let mut ask = |account: &str| {
        match_target(
            &fx.catalog,
            account,
            "acme-1",
            None,
            &now,
            &mut site,
            &ledger,
            &|| NOW,
        )
        .unwrap()
    };
    assert_eq!(ask("e").chosen_offer.unwrap().account, "e");
    let refused = ask("b");
    assert_eq!(
        refused.decision,
        Decision::NoEligible {
            reason: "not here".into()
        }
    );
    assert_eq!(refused.skipped[0].reason, "not here");
    assert_eq!(site.read, ["e/plan"]);
}
