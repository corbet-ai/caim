//! `caim`-owned integration tests over the public matching API, end-to-end:
//! catalogue load → offer derivation → `match_order`, on a self-contained
//! tempdir fixture (see `tests/common/`). No network, no wall-clock: `now`
//! is the fixed epoch in `common::NOW`.

mod common;

use cai_m::{Catalog, Decision, Order, OrderType, PriceLimit, Zone, match_order};
use caio::{ObservationStatus, PoolObservation};
use cais::Ledger;
use common::{ACCESS, ACCOUNT, KIND, MODEL, POOL, dirs};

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

fn ledger(dir: &tempfile::TempDir) -> Ledger {
    Ledger::new(dir.path().join("state"))
}

#[test]
fn loads_derives_one_offer_and_takes_on_unmetered_pool() {
    let dir = tempfile::tempdir().unwrap();
    common::write_catalogue(dir.path(), true, KIND);
    let (v, a, p) = dirs(dir.path());
    let cat = Catalog::load(&v, &a, &p).unwrap();

    let offers = cat.derive_offers();
    assert_eq!(offers.len(), 1, "{offers:?}");
    let offer = &offers[0];
    assert_eq!(offer.model, MODEL);
    assert_eq!(offer.account, ACCOUNT);
    assert_eq!(offer.access_id, ACCESS);
    assert_eq!(offer.vendor, common::VENDOR);
    assert_eq!(offer.quota_pools, vec![POOL.to_string()]);

    let plan = match_order(&cat, &order(), &[], &ledger(&dir), common::NOW).unwrap();
    assert!(
        matches!(
            plan.decision,
            Decision::Take { ref account, ref model, .. } if account == ACCOUNT && model == MODEL
        ),
        "{:?}",
        plan.decision
    );
}

#[test]
fn metered_pool_without_observations_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    common::write_catalogue(dir.path(), false, KIND);
    let (v, a, p) = dirs(dir.path());
    let cat = Catalog::load(&v, &a, &p).unwrap();

    // Default order type is NowAnyTier: a single tier whose only pool is
    // metered and unobserved yields NoEligible ("unknown capacity"), never Take.
    let plan = match_order(&cat, &order(), &[], &ledger(&dir), common::NOW).unwrap();
    assert!(plan.chosen_offer.is_none());
    assert!(
        matches!(
            plan.decision,
            Decision::NoEligible { ref reason } if reason.contains("unknown capacity")
        ),
        "{:?}",
        plan.decision
    );
}

#[test]
fn stale_observation_yields_no_take() {
    let dir = tempfile::tempdir().unwrap();
    common::write_catalogue(dir.path(), false, KIND);
    let (v, a, p) = dirs(dir.path());
    let cat = Catalog::load(&v, &a, &p).unwrap();

    // Observed 2h before NOW; the pool default max_age_secs is 900s.
    let stale_at = common::NOW - 7200;
    let obs = PoolObservation {
        account: ACCOUNT.into(),
        vendor: common::VENDOR.into(),
        pool: POOL.into(),
        unit: "percent".into(),
        capacity: 100.0,
        protected_reserve: 0.0,
        left: Some(90.0),
        resets_at: None,
        observed_at: caio::time::format_rfc3339(stale_at),
        age_secs: 7200,
        source: "test".into(),
        status: ObservationStatus::Ok,
        windows: vec![],
        error: None,
    };
    let plan = match_order(&cat, &order(), &[obs], &ledger(&dir), common::NOW).unwrap();
    assert!(plan.chosen_offer.is_none());
    assert!(!matches!(plan.decision, Decision::Take { .. }));
    assert!(
        matches!(
            plan.decision,
            Decision::NoEligible { ref reason } if reason.contains("unknown capacity")
        ),
        "{:?}",
        plan.decision
    );
}

#[test]
fn kind_missing_from_vocab_is_rejected_at_load() {
    let dir = tempfile::tempdir().unwrap();
    // Vocabulary declares a different kind id than the profile file.
    common::write_catalogue(dir.path(), true, "unrelated-kind");
    let (v, a, p) = dirs(dir.path());
    let err = Catalog::load(&v, &a, &p).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains(KIND),
        "error must name the offending kind: {msg}"
    );
    assert!(msg.contains("not declared in p/kinds.toml"), "{msg}");
}

#[test]
fn nothing_extra_rejects_credits_and_accepts_free_or_subscription() {
    let dir = tempfile::tempdir().unwrap();
    common::write_catalogue(dir.path(), true, KIND);
    let (v, a, p) = dirs(dir.path());
    let acct_path = a.join("acme-main.toml");
    let base_acct = std::fs::read_to_string(&acct_path).unwrap();

    for (form, expect_take) in [
        ("credits", false),
        ("metered", false),
        ("free", true),
        ("subscription", true),
    ] {
        std::fs::write(
            &acct_path,
            base_acct.replace("form = \"free\"", &format!("form = \"{form}\"")),
        )
        .unwrap();
        let cat = Catalog::load(&v, &a, &p).unwrap();
        let mut ord = order();
        ord.price_limit = PriceLimit::NothingExtra;
        let plan = match_order(&cat, &ord, &[], &ledger(&dir), common::NOW).unwrap();
        assert_eq!(
            matches!(plan.decision, Decision::Take { .. }),
            expect_take,
            "form={form}: {:?}",
            plan.decision
        );
    }
}
