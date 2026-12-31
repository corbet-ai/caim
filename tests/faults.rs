//! Cases where matching once gave a wrong offer, lane count or waiting time.

// Each test file uses a part of the shared fixture.
#[allow(dead_code)]
mod common;

use std::path::Path;

use cai_m::{
    Catalog, Decision, Hurdle, Order, OrderType, PriceLimit, Zone, match_order, match_target_offer,
};
use caio::PoolObservation;
use cais::{HolderProcess, Ledger, TakeOutcome, TakeRequest};
use common::{ACCOUNT, KIND, MODEL, NOW, POOL, dirs};

const SECOND: &str = "acme-main/second";

fn edit(root: &Path, file: &str, from: &str, to: &str) {
    let path = root.join(file);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{file}: {from}");
    std::fs::write(path, text.replacen(from, to, 1)).unwrap();
}

fn catalogue(
    unmetered: bool,
    change: impl FnOnce(&Path),
) -> (tempfile::TempDir, anyhow::Result<Catalog>) {
    let dir = tempfile::tempdir().unwrap();
    common::write_catalogue(dir.path(), unmetered, KIND);
    change(dir.path());
    let (v, a, p) = dirs(dir.path());
    let catalog = Catalog::load(&v, &a, &p);
    (dir, catalog)
}

/// Add a second pool to the account, with `extra` lines.
fn second_pool(root: &Path, extra: &str) {
    let path = root.join("a/acme-main.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let pool = format!(
        "[[pools]]\nid = \"{SECOND}\"\nunit = \"percent\"\ncapacity = 100.0\n\
         protected_reserve = 0.0\nunmetered = false\n{extra}\n"
    );
    std::fs::write(path, format!("{text}{pool}")).unwrap();
}

fn order(order_type: OrderType) -> Order {
    Order {
        kind: KIND.into(),
        tier: None,
        order_type,
        deadline: None,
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

fn reading(pool: &str, left: f64, resets_at: Option<&str>) -> PoolObservation {
    serde_json::from_value(serde_json::json!({
        "account": ACCOUNT, "vendor": "acme", "pool": pool, "unit": "percent",
        "capacity": 100.0, "protected_reserve": 10.0,
        "source": "command", "status": "ok", "left": left, "resets_at": resets_at,
        "observed_at": caio::time::format_rfc3339(NOW), "age_secs": 0, "windows": [],
    }))
    .unwrap()
}

#[test]
fn a_tier_that_needs_tools_takes_no_access_without_them() {
    for (tools, taken) in [(true, true), (false, false)] {
        let (dir, catalog) = catalogue(true, |root| {
            edit(
                root,
                "v/acme.toml",
                "tools = true",
                &format!("tools = {tools}"),
            );
        });
        let ledger = Ledger::new(dir.path().join("state"));
        let plan = match_order(
            &catalog.unwrap(),
            &order(OrderType::NowAnyTier),
            &[],
            &ledger,
            NOW,
        )
        .unwrap();
        assert_eq!(
            matches!(plan.decision, Decision::Take { .. }),
            taken,
            "tools = {tools}: {:?}",
            plan.decision
        );
    }
}

#[test]
fn two_profiles_of_one_kind_are_refused() {
    let (_dir, catalog) = catalogue(true, |root| {
        let kinds = root.join("p/kinds");
        std::fs::copy(kinds.join("planning.toml"), kinds.join("again.toml")).unwrap();
    });
    let Err(error) = catalog else {
        panic!("two profiles of one kind were loaded");
    };
    let error = format!("{error:#}");
    assert!(error.contains("planning"), "{error}");
}

#[test]
fn a_job_that_names_no_access_gets_the_enabled_one() {
    let (dir, catalog) = catalogue(true, |root| {
        edit(
            root,
            "v/acme.toml",
            "[[models]]",
            "[[access]]\nid = \"acme-first\"\npath = \"h\"\noutput = \"text\"\n\
             timeout_secs = 600\nargv = [\"other\"]\n[[models]]",
        );
        edit(
            root,
            "v/acme.toml",
            "access = [\"acme-cli\"]",
            "access = [\"acme-first\", \"acme-cli\"]",
        );
    });
    let catalog = catalog.unwrap();
    let ledger = Ledger::new(dir.path().join("state"));
    let target = |access| {
        match_target_offer(
            &catalog,
            ACCOUNT,
            MODEL,
            access,
            &order(OrderType::NowAnyTier),
            &[],
            &ledger,
            NOW,
        )
        .unwrap()
    };
    let plan = target(None);
    let chosen = plan.chosen_offer.expect("the enabled access");
    assert_eq!(chosen.access_id, "acme-cli");
    // An access named by the job is that one or none.
    let named = target(Some("acme-first"));
    assert!(matches!(named.decision, Decision::NoEligible { .. }));
}

#[test]
fn a_pool_without_a_lane_limit_keeps_the_limit_of_another() {
    for (first, lanes) in [("lanes = 1\n", 1), ("", 0)] {
        let (_dir, catalog) = catalogue(true, |root| {
            edit(
                root,
                "a/acme-main.toml",
                "unit = ",
                &format!("{first}unit = "),
            );
            second_pool(root, "");
        });
        assert_eq!(catalog.unwrap().derive_offers()[0].lanes, lanes);
    }
}

#[test]
fn the_reset_to_wait_for_is_that_of_what_blocks() {
    let (early, late) = ("2027-02-01T00:00:00Z", "2027-02-08T00:00:00Z");
    let (dir, catalog) = catalogue(false, |root| second_pool(root, ""));
    let catalog = catalog.unwrap();
    let ledger = Ledger::new(dir.path().join("state"));
    let reset = |first: PoolObservation, second: PoolObservation| {
        let plan = match_order(
            &catalog,
            &order(OrderType::ThisTierWait),
            &[first, second],
            &ledger,
            NOW,
        )
        .unwrap();
        match plan.decision {
            Decision::Wait {
                earliest_reset_at, ..
            } => earliest_reset_at,
            other => panic!("{other:?}"),
        }
    };
    let healthy = reading(POOL, 90.0, Some(early));
    let empty = reading(SECOND, 0.0, Some(late));
    assert_eq!(reset(healthy, empty).as_deref(), Some(late));
    // Both pools are needed: the offer is back when the later one is.
    let both = reset(
        reading(POOL, 0.0, Some(early)),
        reading(SECOND, 0.0, Some(late)),
    );
    assert_eq!(both.as_deref(), Some(late));
    // Nobody said when the other one is back.
    let unsaid = reset(reading(POOL, 0.0, Some(early)), reading(SECOND, 0.0, None));
    assert_eq!(unsaid, None);
}

#[test]
fn busy_lanes_are_waited_for_and_hide_no_reset() {
    let reset = "2027-02-08T00:00:00Z";
    let (dir, catalog) = catalogue(false, |root| {
        edit(root, "a/acme-main.toml", "unit = ", "lanes = 1\nunit = ");
    });
    let catalog = catalog.unwrap();
    let ledger = Ledger::new(dir.path().join("state"));
    let taken = ledger
        .take(&TakeRequest {
            offer_key: format!("{ACCOUNT}/{MODEL}/acme-cli"),
            lanes: 1,
            ..TakeRequest::pool_only(
                POOL.into(),
                1.0,
                "test".into(),
                100.0,
                0.0,
                900,
                true,
                HolderProcess::current().unwrap(),
            )
        })
        .unwrap();
    assert!(matches!(taken, TakeOutcome::Granted(_)), "{taken:?}");
    for (order_type, left, expected) in [
        (OrderType::DeadlineThenUpgrade, 90.0, None),
        (OrderType::ThisTierWait, 90.0, None),
        (OrderType::DeadlineThenUpgrade, 0.0, Some(reset)),
        (OrderType::ThisTierWait, 0.0, Some(reset)),
    ] {
        let seen = [reading(POOL, left, Some(reset))];
        let plan = match_order(&catalog, &order(order_type), &seen, &ledger, NOW).unwrap();
        match plan.decision {
            Decision::Wait {
                earliest_reset_at, ..
            } => assert_eq!(
                earliest_reset_at.as_deref(),
                expected,
                "{order_type} {left}"
            ),
            other => panic!("{order_type} {left}: {other:?}"),
        }
    }
}

#[test]
fn a_past_reset_is_no_reason_to_wait() {
    let (dir, catalog) = catalogue(false, |root| {
        std::fs::write(
            root.join("a/acme-up.toml"),
            r#"
title = "Acme up (synthetic)"
vendor = "acme"
form = "free"
zones = ["public"]
enabled_access = ["acme-cli"]
[[pools]]
id = "acme-up/plan"
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
"#,
        )
        .unwrap();
        edit(
            root,
            "p/order.toml",
            "account_order = [\"acme-main\"]",
            "account_order = [\"acme-main\", \"acme-up\"]",
        );
        let kind_path = root.join("p/kinds/planning.toml");
        let text = std::fs::read_to_string(&kind_path).unwrap();
        std::fs::write(
            kind_path,
            format!(
                "{text}\n[[tiers]]\nid = \"high\"\n[tiers.settings]\ntools = true\n\
                 [[tiers.candidates]]\naccount = \"acme-up\"\nmodel = \"acme-1\"\naccess = \"acme-cli\"\n"
            ),
        )
        .unwrap();
    });
    let catalog = catalog.unwrap();
    let ledger = Ledger::new(dir.path().join("state"));
    let deadline = caio::time::format_rfc3339(NOW + 3600);

    let mut d_order = order(OrderType::DeadlineThenUpgrade);
    d_order.deadline = Some(deadline);

    for (label, reset_epoch, expect_wait) in [
        ("past", NOW - 600, false),
        ("now", NOW, false),
        ("before deadline", NOW + 1800, true),
        ("at deadline", NOW + 3600, true),
        ("after deadline", NOW + 4200, false),
    ] {
        let reset = caio::time::format_rfc3339(reset_epoch);
        let plan = match_order(
            &catalog,
            &d_order,
            &[reading(POOL, 0.0, Some(&reset))],
            &ledger,
            NOW,
        )
        .unwrap();
        if expect_wait {
            match plan.decision {
                Decision::Wait {
                    tier,
                    earliest_reset_at,
                    ..
                } => {
                    assert_eq!(tier, "standard", "{label}");
                    assert_eq!(
                        earliest_reset_at.as_deref(),
                        Some(reset.as_str()),
                        "{label}"
                    );
                }
                other => panic!("{label}: expected Wait, got {other:?}"),
            }
        } else {
            match plan.decision {
                Decision::Upgrade { to_tier, .. } => {
                    assert_eq!(to_tier, "high", "{label}");
                }
                other => panic!("{label}: expected Upgrade, got {other:?}"),
            }
        }
    }

    let past = caio::time::format_rfc3339(NOW - 600);
    let plan = match_order(
        &catalog,
        &order(OrderType::ThisTierWait),
        &[reading(POOL, 0.0, Some(&past))],
        &ledger,
        NOW,
    )
    .unwrap();
    match plan.decision {
        Decision::Wait {
            earliest_reset_at, ..
        } => assert_eq!(earliest_reset_at, None),
        other => panic!("this-tier-wait past: expected Wait, got {other:?}"),
    }
}

/// Whoever ordered has to learn whether to come back or to change the order, and in words that
/// need no manual.
#[test]
fn what_is_in_the_way_says_whether_it_passes() {
    let (dir, catalog) = catalogue(false, |root| {
        edit(
            root,
            "a/acme-main.toml",
            "protected_reserve = 0.0",
            "protected_reserve = 10.0",
        );
    });
    let catalog = catalog.unwrap();
    let ledger = Ledger::new(dir.path().join("state"));
    let failed = |kind: &str| -> PoolObservation {
        let mut broken = serde_json::to_value(reading(POOL, 0.0, None)).unwrap();
        broken["status"] = "error".into();
        broken["left"] = serde_json::Value::Null;
        broken["error"] = serde_json::json!({ "kind": kind });
        serde_json::from_value(broken).unwrap()
    };
    let reset = "2027-02-08T00:00:00Z";
    for (seen, hurdle, words) in [
        (
            failed("timed_out"),
            Hurdle::Unread,
            "what is left of acme-main/plan could not be read: its program did not answer in time",
        ),
        // Nobody signs in by waiting.
        (
            failed("auth_error"),
            Hurdle::NotHere,
            "what is left of acme-main/plan could not be read: nobody is signed in there",
        ),
        (
            reading(POOL, 0.0, Some(reset)),
            Hurdle::UsedUp,
            "acme-main/plan is used up until 2027-02-08T00:00:00Z",
        ),
        (
            reading(POOL, 9.0, None),
            Hurdle::UsedUp,
            "acme-main/plan has 9% left, and 10% is kept back",
        ),
        (
            reading(POOL, 10.5, Some(reset)),
            Hurdle::UsedUp,
            "acme-main/plan has 10.5% left until 2027-02-08T00:00:00Z, and 10% is kept back (an \
             order counts for 1%)",
        ),
    ] {
        let back = (hurdle == Hurdle::UsedUp)
            .then(|| seen.resets_at.clone())
            .flatten();
        let plan = match_order(
            &catalog,
            &order(OrderType::NowAnyTier),
            &[seen],
            &ledger,
            NOW,
        )
        .unwrap();
        let offer = &plan.skipped[0];
        assert_eq!((offer.hurdle, offer.reason.as_str()), (hurdle, words));
        assert_eq!(plan.free_again_at, back, "{words}");
        assert_eq!(hurdle.passes(), hurdle != Hurdle::NotHere);
    }
}
