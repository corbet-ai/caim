//! The data files belong to other repositories: an added field holds nothing up, one about
//! zones, prices or rights refuses the file, and an account that is off is offered to nobody
//! who does not name it.

// Each test file uses a part of the shared fixture.
#[allow(dead_code)]
mod common;

use std::path::Path;

use cai_m::{
    Catalog, Decision, Order, OrderType, PriceLimit, Zone, match_order, match_target_offer,
};
use cais::Ledger;
use common::{ACCESS, ACCOUNT, KIND, MODEL, dirs};

fn catalogue(edit: impl FnOnce(&Path)) -> (tempfile::TempDir, anyhow::Result<Catalog>) {
    let dir = tempfile::tempdir().unwrap();
    common::write_catalogue(dir.path(), true, KIND);
    edit(dir.path());
    let (v, a, p) = dirs(dir.path());
    let catalog = Catalog::load(&v, &a, &p);
    (dir, catalog)
}

/// The vendors and the kinds of work are the same for everybody; who has an account is not.
#[test]
fn a_catalogue_without_folders_holds_what_is_built_in_and_offers_nothing() {
    let catalog = Catalog::declared(None, None, None).unwrap();
    assert!(!catalog.vendors.is_empty() && !catalog.kinds_vocab.is_empty());
    assert!(catalog.accounts.is_empty() && catalog.kinds.is_empty());
    assert!(catalog.derive_offers().is_empty());

    // An account of one's own at a built-in vendor is enough for an offer.
    let dir = tempfile::tempdir().unwrap();
    common::write_catalogue(dir.path(), true, KIND);
    let (_, accounts, _) = dirs(dir.path());
    let file = accounts.join("acme-main.toml");
    let (vendor, sheet) = catalog.vendors.first_key_value().unwrap();
    let mine = std::fs::read_to_string(&file)
        .unwrap()
        .replace("vendor = \"acme\"", &format!("vendor = {vendor:?}"))
        .replace(ACCESS, &sheet.models[0].access[0]);
    std::fs::write(&file, mine).unwrap();
    let catalog = Catalog::declared(None, Some(&accounts), None).unwrap();
    let offers = catalog.derive_offers();
    assert!(!offers.is_empty() && offers.iter().all(|o| o.account == ACCOUNT));
}

/// Put `line` above the first table of a file, or with `after` below its last.
fn add(root: &Path, file: &str, line: &str, after: bool) {
    let path = root.join(file);
    let text = std::fs::read_to_string(&path).unwrap();
    let text = if after {
        format!("{text}\n{line}\n")
    } else {
        format!("{line}\n{text}")
    };
    std::fs::write(path, text).unwrap();
}

const FILES: [&str; 4] = [
    "a/acme-main.toml",
    "p/order.toml",
    "p/kinds/planning.toml",
    "p/kinds.toml",
];

fn order() -> Order {
    Order {
        kind: KIND.into(),
        tier: None,
        order_type: OrderType::NowAnyTier,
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

#[test]
fn an_added_field_is_passed_over_in_every_file() {
    for file in FILES {
        for (line, after) in [("added = 1", false), ("added = 1", true)] {
            let (_dir, catalog) = catalogue(|root| add(root, file, line, after));
            assert!(catalog.is_ok(), "{file} {line}: {:?}", catalog.err());
        }
    }
}

#[test]
fn a_binding_field_or_a_newer_schema_refuses_the_file() {
    for file in FILES {
        for line in [
            "zones_extra = []",
            "price_cached = 1",
            "serves = [\"a@b.example\"]",
            "added = { deny = [1] }",
            "schema = 2",
        ] {
            let (_dir, catalog) = catalogue(|root| add(root, file, line, false));
            assert!(catalog.is_err(), "{file}: {line}");
        }
    }
    // `off` where it is not a known field, so that it would be lost.
    let (_dir, catalog) = catalogue(|root| add(root, "a/acme-main.toml", "off = true", true));
    assert!(catalog.is_err(), "off on a pool");
}

#[test]
fn an_account_that_is_off_serves_only_a_job_that_names_it() {
    let off = "off = { since = \"2026-12-22\", reason = \"no login\" }";
    let (dir, catalog) = catalogue(|root| add(root, "a/acme-main.toml", off, false));
    let catalog = catalog.unwrap();
    let ledger = Ledger::new(dir.path().join("state"));

    // The only account there is.
    assert!(catalog.derive_offers().is_empty());
    for (kind, tier) in [
        (None, None),
        (None, Some("standard")),
        (Some(KIND), None),
        (Some(KIND), Some("standard")),
    ] {
        let offers = catalog.offers_for_profile(kind, tier).unwrap();
        assert!(offers.is_empty(), "{kind:?} {tier:?}");
    }
    let plan = match_order(&catalog, &order(), &[], &ledger, common::NOW).unwrap();
    assert!(
        matches!(plan.decision, Decision::NoEligible { .. }),
        "{:?}",
        plan.decision
    );
    assert!(plan.eligible_offers.is_empty());
    assert_eq!(
        plan.skipped[0].reason,
        "this account is switched off since 2026-12-22: no login"
    );

    let named = match_target_offer(
        &catalog,
        ACCOUNT,
        MODEL,
        None,
        &order(),
        &[],
        &ledger,
        common::NOW,
    )
    .unwrap();
    assert!(
        matches!(named.decision, Decision::Take { .. }),
        "{:?}",
        named.decision
    );
}
