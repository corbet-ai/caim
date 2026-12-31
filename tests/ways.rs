//! A model that can be asked directly and through a harness: which way an order takes, and which
//! models see what the order brings along.

#[allow(dead_code)]
mod common;

use cai_m::{
    Catalog, Decision, InputKind, MatchPlan, Order, OrderType, PriceLimit, Zone, match_order,
    match_target_offer,
};
use cais::Ledger;

/// One vendor with two models. Both can be asked directly (`ask`, no tools) and through a harness
/// (`work`, with tools), the direct way first; only the second model sees pictures. Neither
/// access has a command: the card of the harness holds the launches.
struct Fixture {
    dir: tempfile::TempDir,
    catalog: Catalog,
}

fn fixture(tier_tools: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    common::write_catalogue(dir.path(), true, common::KIND);
    let (v, a, p) = common::dirs(dir.path());
    std::fs::write(
        v.join("acme.toml"),
        r#"
title = "Acme (synthetic)"
[[access]]
id = "work"
harness = "acme"
path = "h"
tools = true
[[access]]
id = "ask"
harness = "acme"
path = "g"
tools = false
[[models]]
id = "blind"
maker = "acme"
context_tokens = 1000
access = ["ask", "work"]
[[models]]
id = "sees"
maker = "acme"
context_tokens = 1000
inputs = ["image"]
access = ["ask", "work"]
"#,
    )
    .unwrap();
    let account = a.join("acme-main.toml");
    let text = std::fs::read_to_string(&account).unwrap();
    let text = text.replace("[\"acme-cli\"]", "[\"work\", \"ask\"]");
    std::fs::write(account, text).unwrap();
    std::fs::write(
        p.join("kinds/planning.toml"),
        format!(
            r#"
kind = "planning"
default_tier = "standard"
[[tiers]]
id = "standard"
[tiers.settings]
tools = {tier_tools}
[[tiers.candidates]]
account = "acme-main"
model = "blind"
[[tiers.candidates]]
account = "acme-main"
model = "sees"
"#
        ),
    )
    .unwrap();
    let catalog = Catalog::load(&v, &a, &p).unwrap().with_cards(vec![card()]);
    Fixture { dir, catalog }
}

/// A card with one launch for each way, both for any model.
fn card() -> caih::HarnessCard {
    let mut card = caih::embedded_cards().unwrap().remove(0);
    card.harness = "acme".into();
    let mut launch = card.launches.remove(0);
    let mut named = |id: &str, argv: &[&str]| {
        launch.id = id.into();
        launch.argv = argv.iter().map(|&a| a.to_owned()).collect();
        launch.clone()
    };
    card.launches = vec![
        named("work", &["acme", "--model", "{model}", "--tools"]),
        named("ask", &["acme", "ask", "--model", "{model}"]),
    ];
    card
}

fn order() -> Order {
    Order {
        kind: common::KIND.into(),
        tier: None,
        order_type: OrderType::NowAnyTier,
        deadline: None,
        zone: Zone::Public,
        price_limit: PriceLimit::Any,
        tools: false,
        min_context_tokens: None,
        inputs: Vec::new(),
        exclude_makers: Vec::new(),
        not_maker: None,
        runnable_only: true,
        units: 1.0,
        holder: "test".into(),
    }
}

impl Fixture {
    fn matched(&self, order: &Order) -> MatchPlan {
        let ledger = Ledger::new(self.dir.path().join("state"));
        match_order(&self.catalog, order, &[], &ledger, common::NOW).unwrap()
    }

    fn named(&self, order: &Order, model: &str, access: Option<&str>) -> MatchPlan {
        let ledger = Ledger::new(self.dir.path().join("state"));
        match_target_offer(
            &self.catalog,
            common::ACCOUNT,
            model,
            access,
            order,
            &[],
            &ledger,
            common::NOW,
        )
        .unwrap()
    }
}

/// The model and the way that were taken.
fn taken(plan: &MatchPlan) -> (&str, &str) {
    let offer = plan
        .chosen_offer
        .as_ref()
        .unwrap_or_else(|| panic!("nothing was taken: {:?}", plan.skipped));
    (&offer.model, &offer.access_id)
}

#[test]
fn an_order_without_tools_goes_directly_and_one_with_tools_through_the_harness() {
    let fixture = fixture(false);
    let mut order = order();
    assert_eq!(taken(&fixture.matched(&order)), ("blind", "ask"));
    assert_eq!(taken(&fixture.named(&order, "sees", None)), ("sees", "ask"));
    order.tools = true;
    assert_eq!(taken(&fixture.matched(&order)), ("blind", "work"));
    assert_eq!(
        taken(&fixture.named(&order, "sees", None)),
        ("sees", "work")
    );
    // A way that was named is kept, and the reason it will not do is told.
    let plan = fixture.named(&order, "sees", Some("ask"));
    assert!(plan.chosen_offer.is_none());
    assert!(
        plan.skipped[0].reason.contains("tool"),
        "{:?}",
        plan.skipped
    );
}

#[test]
fn a_tier_that_needs_tools_needs_them_for_every_order() {
    let fixture = fixture(true);
    assert_eq!(taken(&fixture.matched(&order())), ("blind", "work"));
    let listed = fixture
        .catalog
        .offers_for_profile(Some(common::KIND), None)
        .unwrap();
    assert!(
        listed.iter().all(|offer| offer.access_id == "work"),
        "the list shows what an order gets"
    );
}

#[test]
fn the_direct_way_is_not_taken_where_the_account_does_not_open_it() {
    let mut fixture = fixture(false);
    let account = fixture.catalog.accounts.get_mut(common::ACCOUNT).unwrap();
    account.enabled_access = vec!["work".into()];
    assert_eq!(taken(&fixture.matched(&order())), ("blind", "work"));
}

#[test]
fn a_picture_goes_only_to_a_model_that_sees_it() {
    let fixture = fixture(false);
    let mut order = order();
    order.inputs = vec![InputKind::Image];
    let plan = fixture.matched(&order);
    assert_eq!(taken(&plan), ("sees", "ask"));
    let blind = plan.skipped.iter().find(|s| s.model == "blind").unwrap();
    assert!(blind.reason.contains("image"), "{}", blind.reason);
    // One kind it reads is not enough.
    order.inputs.push(InputKind::Pdf);
    assert!(matches!(
        fixture.matched(&order).decision,
        Decision::NoEligible { .. }
    ));
}

#[test]
fn the_card_holds_the_launch_and_the_offer_shows_it() {
    let mut fixture = fixture(false);
    let offers = fixture.catalog.derive_offers();
    let ask = offers
        .iter()
        .find(|offer| offer.model == "sees" && offer.access_id == "ask")
        .unwrap();
    assert!(ask.runnable);
    assert_eq!(ask.argv, ["acme", "ask", "--model", "sees"]);
    // Without a launch of its name in the card nothing starts it, and the offer says so.
    let mut other = card();
    other.launches[1].id = "other".into();
    fixture.catalog = fixture.catalog.with_cards(vec![other]);
    let offers = fixture.catalog.derive_offers();
    assert!(
        offers
            .iter()
            .all(|offer| offer.runnable == (offer.access_id == "work"))
    );
}

#[test]
fn a_model_without_a_size_in_its_sheet_takes_ordinary_orders_only() {
    let mut fixture = fixture(false);
    let vendor = fixture.catalog.vendors.values_mut().next().unwrap();
    vendor.models[0].context_tokens = None;
    vendor.models[1].context_tokens = Some(1_000_000);
    let mut order = order();
    order.min_context_tokens = Some(30_000);
    assert_eq!(taken(&fixture.matched(&order)), ("blind", "ask"));
    order.min_context_tokens = Some(65_000);
    let plan = fixture.matched(&order);
    assert_eq!(taken(&plan), ("sees", "ask"));
    let skipped = &plan.skipped[0].reason;
    assert!(skipped.contains("its sheet does not say"), "{skipped}");
}
