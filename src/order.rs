//! Root order contract and matching (`m`) without ranking logic.
//!
//! Matching strictly follows the declared tier ladder and declared candidate order in
//! `kinds/<kind>.toml`. Smart ranking/optimisation belongs outside `cai`.
//!
//! Fail-closed rules:
//! - Every pool on an offer (including shared pools) must be checked and reserved.
//! - An offer with no matching quota pool never matches.
//! - A reading older than the pool's `max_age_secs` (default 900s), missing, or with non-`ok`
//!   status means capacity UNKNOWN: grants no slot and matches no offer unless the pool is
//!   declared `unmetered = true`.

use std::collections::HashMap;
use std::fmt;

use anyhow::{Result, bail};
use caih::error::{ErrorInfo, ErrorKind};
use caio::{ObservationStatus, PoolObservation};
use cais::{Ledger, LedgerSnapshot, SlotPlan};
use serde::{Deserialize, Serialize};

use crate::data::{
    BillingForm, Catalog, InputKind, Offer, PoolDecl, TierProfile, Zone, tier_needs_tools,
};

/// Result of evaluating a single pool's current capacity under fail-closed age/status rules.
#[derive(Debug, Clone, PartialEq)]
pub enum PoolCapacity {
    Known {
        available: f64,
        unmetered: bool,
        /// Observation epoch seconds when `!unmetered`, or `None` when `unmetered`.
        observed_at: Option<u64>,
    },
    Unknown {
        reason: String,
        /// Whether asking again may help. It does not where a person has to do something first.
        passes: bool,
    },
}

/// Why a plan could not be read, in words for a person, and whether asking again may help.
fn unread(error: &ErrorInfo) -> (String, bool) {
    let (why, passes) = match error.kind {
        ErrorKind::TimedOut => ("its program did not answer in time", true),
        ErrorKind::NetworkError => ("there was no connection", true),
        ErrorKind::RateLimit => ("it was asked too often", true),
        ErrorKind::AuthError => ("nobody is signed in there", false),
        ErrorKind::ObserverMissingBinary => ("the program that tells it is not installed", false),
        ErrorKind::ObserverMisconfigured
        | ErrorKind::ObserverGroupMissing
        | ErrorKind::ObserverProviderMissing => (
            "the account's settings do not fit what its program tells",
            false,
        ),
        // The rest is rare, and whoever looks further needs the code.
        _ => return (format!("its program failed ({error})"), true),
    };
    (why.to_owned(), passes)
}

/// `9%`, `12 requests`: with one digit behind the point at most.
fn amount(n: f64, unit: &str) -> String {
    let n = (n * 10.0).round() / 10.0;
    match unit {
        "percent" => format!("{n}%"),
        unit => format!("{n} {unit}"),
    }
}

/// `5 seconds`, `17 minutes`, `3 hours`, `2 days`: roughly, for a person.
pub fn about(secs: u64) -> String {
    let (n, unit) = match secs {
        0..=119 => (secs, "second"),
        120..=7_199 => (secs / 60, "minute"),
        7_200..=172_799 => (secs / 3_600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    let s = if n == 1 { "" } else { "s" };
    format!("{n} {unit}{s}")
}

/// Evaluate a declared pool's spendable capacity at `now_secs`.
///
/// Fails closed (returns `PoolCapacity::Unknown`) whenever:
/// - the pool is metered (`!decl.unmetered`) and no observation exists,
/// - observation `status != ObservationStatus::Ok`,
/// - `observed_at` is missing/invalid or age exceeds `decl.max_age_secs`, or
/// - `left` is missing or non-finite/negative.
pub fn evaluate_pool_capacity(
    decl: &PoolDecl,
    obs: Option<&PoolObservation>,
    now_secs: u64,
) -> PoolCapacity {
    if decl.unmetered {
        return PoolCapacity::Known {
            available: decl.capacity,
            unmetered: true,
            observed_at: None,
        };
    }
    let unknown = |why: String, passes| PoolCapacity::Unknown {
        reason: format!("what is left of {} {why}", decl.id),
        passes,
    };
    let Some(o) = obs else {
        return unknown("is not known: nobody has read it".to_owned(), true);
    };
    match (o.status, &o.error) {
        (ObservationStatus::Ok, _) => {}
        (ObservationStatus::Error, Some(error)) => {
            let (why, passes) = unread(error);
            return unknown(format!("could not be read: {why}"), passes);
        }
        (ObservationStatus::Error, None) => {
            return unknown("could not be read".to_owned(), true);
        }
        (ObservationStatus::NoMeter | ObservationStatus::ActivityOnly, _) => {
            return unknown("is not known: nothing tells it".to_owned(), false);
        }
    }
    let Some(obs_epoch) = caio::time::parse_rfc3339(&o.observed_at) else {
        return unknown("is not known: its reading has no time".to_owned(), true);
    };
    let age = now_secs.saturating_sub(obs_epoch).max(o.age_secs);
    if age > decl.max_age_secs {
        let (age, most) = (about(age), about(decl.max_age_secs));
        let why = format!("is not known: its last reading is {age} old, and {most} is the most");
        return unknown(why, true);
    }
    let effective_observed_at = obs_epoch.min(now_secs.saturating_sub(o.age_secs));
    match o.left {
        Some(v) if v.is_finite() && v >= 0.0 => PoolCapacity::Known {
            available: v,
            unmetered: false,
            observed_at: Some(effective_observed_at),
        },
        _ => unknown("is not known: its reading names no number".to_owned(), true),
    }
}

/// How an order reacts when its requested tier has no available slot right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrderType {
    /// Take the first available offer across the ladder (requested tier first).
    #[default]
    NowAnyTier,
    /// Stay strictly on the requested tier; wait for a reset if exhausted.
    ThisTierWait,
    /// Wait on the requested tier if a reset arrives by `deadline`; otherwise upgrade tier.
    DeadlineThenUpgrade,
}

impl fmt::Display for OrderType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OrderType::NowAnyTier => f.write_str("now-any-tier"),
            OrderType::ThisTierWait => f.write_str("this-tier-wait"),
            OrderType::DeadlineThenUpgrade => f.write_str("deadline-then-upgrade"),
        }
    }
}

/// Price ceiling on an order.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PriceLimit {
    FreeOnly,
    IncludedOnly,
    /// Only what costs nothing extra: free offers and offers paid by a plan
    /// already (`Free` or `Subscription`). `Credits` and `Metered` never pass,
    /// unlike [`PriceLimit::IncludedOnly`].
    NothingExtra,
    MaxUsdPerMtok(f64),
    #[default]
    Any,
}

impl PriceLimit {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim().to_ascii_lowercase();
        match s.as_str() {
            "free" | "free-only" => Ok(PriceLimit::FreeOnly),
            "included" | "included-only" => Ok(PriceLimit::IncludedOnly),
            "nothing-extra" => Ok(PriceLimit::NothingExtra),
            "any" => Ok(PriceLimit::Any),
            _ => {
                if let Some(num) = s.strip_prefix("max:") {
                    let v: f64 = num.parse()?;
                    if !v.is_finite() || v < 0.0 {
                        bail!("invalid price limit {raw:?}");
                    }
                    Ok(PriceLimit::MaxUsdPerMtok(v))
                } else {
                    bail!(
                        "unknown price limit {raw:?} (expected free-only|included-only|nothing-extra|any|max:N)"
                    )
                }
            }
        }
    }

    pub fn allows(&self, offer: &Offer) -> bool {
        match self {
            PriceLimit::FreeOnly => offer.form == BillingForm::Free,
            PriceLimit::IncludedOnly => matches!(
                offer.form,
                BillingForm::Free | BillingForm::Subscription | BillingForm::Credits
            ),
            PriceLimit::NothingExtra => {
                matches!(offer.form, BillingForm::Free | BillingForm::Subscription)
            }
            PriceLimit::MaxUsdPerMtok(cap) => match offer.form {
                BillingForm::Free | BillingForm::Subscription | BillingForm::Credits => true,
                BillingForm::Metered => offer
                    .price_input_per_mtok
                    .zip(offer.price_output_per_mtok)
                    .is_some_and(|(i, o)| i <= *cap && o <= *cap),
            },
            PriceLimit::Any => true,
        }
    }
}

impl fmt::Display for PriceLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PriceLimit::FreeOnly => f.write_str("free-only"),
            PriceLimit::IncludedOnly => f.write_str("included-only"),
            PriceLimit::NothingExtra => f.write_str("nothing-extra"),
            PriceLimit::MaxUsdPerMtok(v) => write!(f, "max:{v}"),
            PriceLimit::Any => f.write_str("any"),
        }
    }
}

/// The root `cai` order contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    pub kind: String,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub order_type: OrderType,
    /// Optional RFC 3339 UTC deadline (used by `deadline-then-upgrade`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    pub zone: Zone,
    #[serde(default)]
    pub price_limit: PriceLimit,
    /// The work needs tools: to read more than what is sent along, to run something, to write
    /// files. Without them a model may be asked directly, where it can be.
    #[serde(default)]
    pub tools: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_context_tokens: Option<u64>,
    /// What comes along besides text; only a model that reads all of it is taken.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<InputKind>,
    #[serde(default)]
    pub exclude_makers: Vec<String>,
    /// Reviewer orders: only offers whose maker differs from this maker are eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_maker: Option<String>,
    #[serde(default = "default_true")]
    pub runnable_only: bool,
    #[serde(default = "default_units")]
    pub units: f64,
    #[serde(default = "default_holder")]
    pub holder: String,
}

fn default_true() -> bool {
    true
}
fn default_units() -> f64 {
    1.0
}
fn default_holder() -> String {
    "dry-run".into()
}

/// What stands between an order and an offer, as far as it decides what to do next. The words for
/// a person are in [`SkippedOffer::reason`]; a program goes by this and never by the words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Hurdle {
    /// As many orders run on it as it takes at a time.
    Busy,
    /// What is left of its plan could not be read, and nothing is taken blindly.
    Unread,
    /// Its plan is used up, or down to what is kept back.
    UsedUp,
    /// The order has tried it.
    Tried,
    /// It cannot be used from here as things are set up: switched off, not installed, nobody
    /// signed in, not allowed by the settings.
    NotHere,
    /// The order and the offer do not fit together: the zone, the price, the maker, what comes
    /// along.
    Unfit,
}

impl Hurdle {
    /// Whether the same order may be taken later though nobody changes anything.
    pub fn passes(self) -> bool {
        matches!(self, Hurdle::Busy | Hurdle::Unread | Hurdle::UsedUp)
    }
}

/// Why a candidate was skipped during matching.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkippedOffer {
    pub account: String,
    pub model: String,
    pub tier: String,
    pub hurdle: Hurdle,
    pub reason: String,
}

/// Outcome of matching an order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Decision {
    Take {
        tier: String,
        account: String,
        model: String,
        pool: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pools: Vec<String>,
    },
    Upgrade {
        from_tier: String,
        to_tier: String,
        account: String,
        model: String,
        pool: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pools: Vec<String>,
    },
    Wait {
        tier: String,
        earliest_reset_at: Option<String>,
        reason: String,
    },
    NoEligible {
        reason: String,
    },
}

/// Complete dry-run / matching plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchPlan {
    pub order: Order,
    pub resolved_tier: String,
    pub eligible_offers: Vec<Offer>,
    pub skipped: Vec<SkippedOffer>,
    /// When the first of the offers whose plan is used up is back, where one says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_again_at: Option<String>,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen_offer: Option<Offer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_slot: Option<SlotPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_slots: Vec<SlotPlan>,
}

/// What the matcher asks of the place it matches for, one candidate after the other.
///
/// The declarations say what may be used. Whether it can be used *here* (is the launcher
/// installed, does the cage know the harness) and what is left of a quota is known to the caller
/// only, and finding out may take long: a plan's own quota command was measured at twenty seconds
/// on a busy machine. So the matcher asks when it comes to a candidate, and never earlier.
pub trait Site {
    /// Why `offer` cannot be used here, if it cannot. Asked once everything declared speaks for
    /// the offer, and before its quota is read.
    fn refuses(&mut self, offer: &Offer) -> Option<String> {
        let _ = offer;
        None
    }

    /// The newest reading of each of `pools`, as far as there is one. A pool without a reading
    /// has an unknown capacity, and its offers are passed over.
    fn readings(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>>;
}

/// The readings a caller took beforehand; nothing is refused.
struct Given<'o>(&'o [PoolObservation]);

impl Site for Given<'_> {
    fn readings(&mut self, pools: &[String]) -> Result<Vec<PoolObservation>> {
        let wanted = |o: &&PoolObservation| pools.contains(&o.pool);
        Ok(self.0.iter().filter(wanted).cloned().collect())
    }
}

/// How far the matcher walks down the candidates.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Until {
    /// To the first offer that can be taken: for a caller about to start it.
    FirstTaken,
    /// To the last candidate: for a caller that wants to see all of them.
    Last,
}

/// Match `order` strictly in declared tier/candidate order (no ranking logic).
pub fn match_order(
    catalog: &Catalog,
    order: &Order,
    observations: &[PoolObservation],
    ledger: &Ledger,
    now_secs: u64,
) -> Result<MatchPlan> {
    match_order_excluding(catalog, order, observations, ledger, now_secs, &[])
}

/// Match `order` strictly in declared tier/candidate order, excluding any `(account, model)` pairs
/// in `skip_offers` (e.g. already attempted on attempt 1 or lost a concurrent slot race).
pub fn match_order_excluding(
    catalog: &Catalog,
    order: &Order,
    observations: &[PoolObservation],
    ledger: &Ledger,
    now_secs: u64,
    skip_offers: &[(String, String)],
) -> Result<MatchPlan> {
    match_order_excluding_access(
        catalog,
        order,
        observations,
        ledger,
        now_secs,
        skip_offers,
        &[],
    )
}

/// As [`match_order_excluding`], also skipping exact `(account, model, access)` offers already
/// attempted (step-up may retry the same account/model through a different access path).
pub fn match_order_excluding_access(
    catalog: &Catalog,
    order: &Order,
    observations: &[PoolObservation],
    ledger: &Ledger,
    now_secs: u64,
    skip_offers: &[(String, String)],
    skip_access: &[(String, String, String)],
) -> Result<MatchPlan> {
    walk(
        catalog,
        order,
        &mut Given(observations),
        ledger,
        &|| now_secs,
        skip_offers,
        skip_access,
        Until::Last,
    )
}

/// As [`match_order_excluding_access`], for a caller about to start what is found: `site` is
/// asked about each candidate when its turn comes, and the walk ends at the first offer that can
/// be taken. So `eligible_offers` holds that one at most, and `skipped` what came before it.
///
/// The decision is the same as after a full walk: the requested tier is walked first, and the
/// first offer there, or else the first one of the other tiers, is what a full walk chooses too.
/// `clock` is read anew for each candidate, since a reading may take long.
pub fn match_first(
    catalog: &Catalog,
    order: &Order,
    site: &mut dyn Site,
    ledger: &Ledger,
    clock: &dyn Fn() -> u64,
    skip_offers: &[(String, String)],
    skip_access: &[(String, String, String)],
) -> Result<MatchPlan> {
    walk(
        catalog,
        order,
        site,
        ledger,
        clock,
        skip_offers,
        skip_access,
        Until::FirstTaken,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk(
    catalog: &Catalog,
    order: &Order,
    site: &mut dyn Site,
    ledger: &Ledger,
    clock: &dyn Fn() -> u64,
    skip_offers: &[(String, String)],
    skip_access: &[(String, String, String)],
    until: Until,
) -> Result<MatchPlan> {
    let Some(kp) = catalog.kinds.get(&order.kind) else {
        bail!("{}", catalog.unserved(&order.kind));
    };
    let req_tier_id = order.tier.as_deref().unwrap_or(&kp.default_tier);
    let Some(req_idx) = kp.tiers.iter().position(|t| t.id == req_tier_id) else {
        bail!("kind {:?} has no tier {:?}", order.kind, req_tier_id);
    };

    let tier_sequence: Vec<(usize, &TierProfile)> = match order.order_type {
        OrderType::ThisTierWait => vec![(req_idx, &kp.tiers[req_idx])],
        OrderType::DeadlineThenUpgrade => kp.tiers.iter().enumerate().skip(req_idx).collect(),
        OrderType::NowAnyTier => {
            let mut seq = Vec::with_capacity(kp.tiers.len());
            seq.push((req_idx, &kp.tiers[req_idx]));
            for (i, t) in kp.tiers.iter().enumerate().skip(req_idx + 1) {
                seq.push((i, t));
            }
            for (i, t) in kp.tiers.iter().enumerate().take(req_idx).rev() {
                seq.push((i, t));
            }
            seq
        }
    };

    let deadline_epoch = order
        .deadline
        .as_deref()
        .and_then(caio::time::parse_rfc3339);
    if order.order_type == OrderType::DeadlineThenUpgrade
        && order.deadline.is_some()
        && deadline_epoch.is_none()
    {
        bail!("invalid RFC 3339 deadline {:?}", order.deadline);
    }

    let mut eligible_offers = Vec::new();
    let mut skipped = Vec::new();
    let mut req_tier_known_blocked_count = 0usize;
    let mut req_tier_lane_blocked_count = 0usize;
    let mut req_tier_unknown_count = 0usize;
    let mut other_tier_unknown_count = 0usize;
    let mut req_tier_resets: Vec<(u64, String)> = Vec::new();
    // Of the other tiers too: an order that may take any of them can be given again then.
    let mut resets: Vec<(u64, String)> = Vec::new();

    let mut chosen_req: Option<(Offer, Vec<SlotPlan>)> = None;
    let mut chosen_other: Option<(String, Offer, Vec<SlotPlan>)> = None;

    'tiers: for (tidx, tp) in &tier_sequence {
        let is_req_tier = *tidx == req_idx;
        // The larger of the two: an order that knows how much it brings does not lift what the
        // tier asks for.
        let min_ctx = order.min_context_tokens.max(tp.settings.min_context_tokens);
        let needs_tools = order.tools || tier_needs_tools(tp);

        for cand in &tp.candidates {
            let mut skip = |hurdle, reason| {
                skipped.push(SkippedOffer {
                    account: cand.account.clone(),
                    model: cand.model.clone(),
                    tier: tp.id.clone(),
                    hurdle,
                    reason,
                });
            };
            let triple_attempted = skip_access.iter().any(|(a, m, acc)| {
                a == &cand.account
                    && m == &cand.model
                    && (acc.is_empty()
                        || cand.access.as_deref() == Some(acc.as_str())
                        || (cand.access.is_none() && acc.is_empty()))
            });
            if skip_offers
                .iter()
                .any(|(a, m)| a == &cand.account && m == &cand.model)
                || triple_attempted
            {
                skip(Hurdle::Tried, "already attempted".to_owned());
                continue;
            }

            if let Some(off) = catalog.off(&cand.account) {
                let why = format!(
                    "this account is switched off since {}: {}",
                    off.since, off.reason
                );
                skip(Hurdle::NotHere, why);
                continue;
            }
            let Some(offer) = catalog.derive_candidate_offer(kp, tp, cand, needs_tools) else {
                let why = if catalog.is_model_disallowed(&cand.account, &cand.model) {
                    NOT_ALLOWED
                } else {
                    "the settings name no way to it"
                };
                skip(Hurdle::NotHere, why.to_owned());
                continue;
            };

            if skip_access.iter().any(|(a, m, acc)| {
                a == &offer.account
                    && m == &offer.model
                    && (acc.is_empty() || *acc == offer.access_id)
            }) {
                skip(Hurdle::Tried, "already attempted (access)".to_owned());
                continue;
            }
            if let Some((hurdle, why)) = static_reject_reason(&offer, order, needs_tools, min_ctx) {
                skip(hurdle, why);
                continue;
            }

            // Every executable offer must map to at least one declared quota pool (fail closed on
            // unmatched quota_group).
            if offer.quota_pools.is_empty() {
                skip(Hurdle::NotHere, NO_POOL.to_owned());
                continue;
            }

            if let Some(why) = site.refuses(&offer) {
                skip(Hurdle::NotHere, why);
                continue;
            }

            // Evaluate EVERY pool on this offer (including shared pools) under fail-closed rules.
            // The snapshot is taken after the readings, for a reading may take long and others
            // take slots meanwhile. It is ONE read-only view under `state.lock`: it never changes
            // `slots.json` or `observe-cache.json`, and gives BOTH lane counts and pool states by
            // the same counting/busy code as admission.
            let readings = site.readings(&offer.quota_pools)?;
            let obs_by_pool: HashMap<&str, &PoolObservation> =
                readings.iter().map(|o| (o.pool.as_str(), o)).collect();
            let snapshot = ledger.snapshot_readonly()?;
            let eval =
                evaluate_offer_pools(catalog, &offer, order, &obs_by_pool, &snapshot, clock())?;
            if let Some((hurdle, why)) = eval.blocked {
                if is_req_tier {
                    req_tier_resets.extend(eval.resets.iter().cloned());
                }
                resets.extend(eval.resets);
                // Unknown capacity ALWAYS fails closed before busy-lanes/quota-wait: on a
                // multi-pool offer, if any pool has unknown capacity we must never turn
                // NoEligible into Decision::Wait just because lanes are full.
                if eval.blocked_by_unknown {
                    if is_req_tier {
                        req_tier_unknown_count += 1;
                    } else {
                        other_tier_unknown_count += 1;
                    }
                } else if hurdle == Hurdle::Busy && is_req_tier {
                    req_tier_lane_blocked_count += 1;
                } else if is_req_tier {
                    req_tier_known_blocked_count += 1;
                }
                skip(hurdle, why);
                continue;
            }

            eligible_offers.push(offer.clone());

            if is_req_tier && chosen_req.is_none() {
                chosen_req = Some((offer, eval.plans));
            } else if !is_req_tier && chosen_other.is_none() {
                chosen_other = Some((tp.id.clone(), offer, eval.plans));
            }
            if until == Until::FirstTaken {
                break 'tiers;
            }
        }
    }

    req_tier_resets.sort_by_key(|(ep, _)| *ep);
    let earliest_reset = req_tier_resets.first().map(|(_, s)| s.clone());
    let earliest_reset_epoch = req_tier_resets.first().map(|(ep, _)| *ep);
    let free_again_at = resets.into_iter().min().map(|(_, s)| s);

    let (decision, chosen_offer, planned_slots) = if let Some((offer, plans)) = chosen_req {
        let pools: Vec<String> = plans.iter().map(|p| p.pool.clone()).collect();
        let pool = pools.first().cloned();
        (
            Decision::Take {
                tier: req_tier_id.to_owned(),
                account: offer.account.clone(),
                model: offer.model.clone(),
                pool,
                pools,
            },
            Some(offer),
            plans,
        )
    } else {
        match order.order_type {
            OrderType::ThisTierWait => {
                if req_tier_lane_blocked_count > 0 {
                    (
                        Decision::Wait {
                            tier: req_tier_id.to_owned(),
                            earliest_reset_at: None,
                            reason: format!("tier {req_tier_id} is busy"),
                        },
                        None,
                        Vec::new(),
                    )
                } else if req_tier_known_blocked_count > 0 {
                    (
                        Decision::Wait {
                            tier: req_tier_id.to_owned(),
                            earliest_reset_at: earliest_reset,
                            reason: format!("the plans for tier {req_tier_id} are used up"),
                        },
                        None,
                        Vec::new(),
                    )
                } else if req_tier_unknown_count > 0 {
                    (
                        Decision::NoEligible {
                            reason: UNREAD.to_owned(),
                        },
                        None,
                        Vec::new(),
                    )
                } else {
                    (
                        Decision::NoEligible {
                            reason: format!("nobody on tier {req_tier_id} fits the order"),
                        },
                        None,
                        Vec::new(),
                    )
                }
            }
            OrderType::DeadlineThenUpgrade => {
                let wait_fits_deadline = match (earliest_reset_epoch, deadline_epoch) {
                    (Some(r), Some(d)) => r <= d,
                    _ => false,
                };
                if req_tier_known_blocked_count > 0 && wait_fits_deadline {
                    (
                        Decision::Wait {
                            tier: req_tier_id.to_owned(),
                            earliest_reset_at: earliest_reset,
                            reason: format!("tier {req_tier_id} is free again before the deadline"),
                        },
                        None,
                        Vec::new(),
                    )
                } else if let Some((to_tier, offer, plans)) = chosen_other {
                    let pools: Vec<String> = plans.iter().map(|p| p.pool.clone()).collect();
                    let pool = pools.first().cloned();
                    (
                        Decision::Upgrade {
                            from_tier: req_tier_id.to_owned(),
                            to_tier,
                            account: offer.account.clone(),
                            model: offer.model.clone(),
                            pool,
                            pools,
                        },
                        Some(offer),
                        plans,
                    )
                } else if req_tier_known_blocked_count > 0 || req_tier_lane_blocked_count > 0 {
                    (
                        Decision::Wait {
                            tier: req_tier_id.to_owned(),
                            earliest_reset_at: earliest_reset,
                            reason: format!("neither tier {req_tier_id} nor a better one is free"),
                        },
                        None,
                        Vec::new(),
                    )
                } else if req_tier_unknown_count > 0 || other_tier_unknown_count > 0 {
                    (
                        Decision::NoEligible {
                            reason: UNREAD.to_owned(),
                        },
                        None,
                        Vec::new(),
                    )
                } else {
                    (
                        Decision::NoEligible {
                            reason: format!("nobody on tier {req_tier_id} or a better one"),
                        },
                        None,
                        Vec::new(),
                    )
                }
            }
            OrderType::NowAnyTier => {
                if let Some((to_tier, offer, plans)) = chosen_other {
                    let pools: Vec<String> = plans.iter().map(|p| p.pool.clone()).collect();
                    let pool = pools.first().cloned();
                    (
                        Decision::Upgrade {
                            from_tier: req_tier_id.to_owned(),
                            to_tier,
                            account: offer.account.clone(),
                            model: offer.model.clone(),
                            pool,
                            pools,
                        },
                        Some(offer),
                        plans,
                    )
                } else if req_tier_unknown_count > 0 || other_tier_unknown_count > 0 {
                    (
                        Decision::NoEligible {
                            reason: UNREAD.to_owned(),
                        },
                        None,
                        Vec::new(),
                    )
                } else {
                    (
                        Decision::NoEligible {
                            reason: "nobody on any tier".to_owned(),
                        },
                        None,
                        Vec::new(),
                    )
                }
            }
        }
    };

    let planned_slot = planned_slots.first().cloned();
    Ok(MatchPlan {
        order: order.clone(),
        resolved_tier: req_tier_id.to_owned(),
        eligible_offers,
        skipped,
        free_again_at,
        decision,
        chosen_offer,
        planned_slot,
        planned_slots,
    })
}

/// Said of a decision where a plan could not be read.
const UNREAD: &str = "what is left of the plans could not be read";
const NO_POOL: &str = "no plan is declared for it, so nobody knows what is left";
const NOT_ALLOWED: &str = "the settings of this account do not allow the model";

struct OfferPoolEval {
    plans: Vec<SlotPlan>,
    /// What blocks the offer, and in words. [`Hurdle::Busy`] where nothing but its lanes do: a
    /// `wait` order waits for one then and never gives up as if nobody fitted.
    blocked: Option<(Hurdle, String)>,
    /// Among what blocks it is a capacity nobody knows. Kept apart from the hurdle, which is
    /// [`Hurdle::NotHere`] where asking again does not help.
    blocked_by_unknown: bool,
    resets: Vec<(u64, String)>,
}

/// ` until <time>` where a block says when it ends and that is still to come.
fn until(resets_at: Option<&str>, now_secs: u64) -> String {
    let ahead = |r: &&str| caio::time::parse_rfc3339(r).is_some_and(|ep| ep > now_secs);
    resets_at
        .filter(ahead)
        .map(|r| format!(" until {r}"))
        .unwrap_or_default()
}

/// Keep the reset time of one thing that blocks an offer, or note that none was said.
/// A reset that is already past or now is no reason to wait.
fn note_reset(
    resets_at: Option<&str>,
    now_secs: u64,
    resets: &mut Vec<(u64, String)>,
    unsaid: &mut bool,
) {
    match resets_at
        .and_then(|r| Some((caio::time::parse_rfc3339(r)?, r.to_owned())))
        .filter(|(ep, _)| *ep > now_secs)
    {
        Some(reset) => resets.push(reset),
        None => *unsaid = true,
    }
}

fn evaluate_offer_pools(
    catalog: &Catalog,
    offer: &Offer,
    order: &Order,
    obs_by_pool: &HashMap<&str, &PoolObservation>,
    snapshot: &LedgerSnapshot,
    now_secs: u64,
) -> Result<OfferPoolEval> {
    let mut blocked: Option<(Hurdle, String)> = None;
    let mut blocked_by_unknown = false;
    let mut plans: Vec<SlotPlan> = Vec::with_capacity(offer.quota_pools.len());
    let mut resets: Vec<(u64, String)> = Vec::new();
    // Lanes belong to the offer: read from the SAME read-only snapshot using the SAME
    // counting/busy predicate as admission (`cais`), never the pool total and never
    // mutating disk. A balance still belongs to the pool (per-pool `active_units` below).
    let offer_key = offer_key_of(offer);
    // Set when something blocks the offer and nobody said until when.
    let mut reset_unsaid = false;

    for pool_id in &offer.quota_pools {
        let Some((_, pool_decl)) = catalog.pool_decl(pool_id) else {
            blocked_by_unknown = true;
            blocked = Some((
                Hurdle::NotHere,
                format!("its plan {pool_id} is not declared"),
            ));
            continue;
        };
        let res_state = snapshot.pool_state(pool_id);
        let obs = obs_by_pool.get(pool_id.as_str()).copied();
        match evaluate_pool_capacity(pool_decl, obs, now_secs) {
            PoolCapacity::Unknown { reason, passes } => {
                blocked_by_unknown = true;
                let hurdle = if passes {
                    Hurdle::Unread
                } else {
                    Hurdle::NotHere
                };
                blocked = Some((hurdle, reason));
            }
            PoolCapacity::Known { available, .. } => {
                // Only a pool that blocks has a reset worth waiting for.
                let resets_at = obs.and_then(|o| o.resets_at.as_deref());
                if available <= 0.0 {
                    note_reset(resets_at, now_secs, &mut resets, &mut reset_unsaid);
                    let until = until(resets_at, now_secs);
                    blocked.get_or_insert_with(|| {
                        (Hurdle::UsedUp, format!("{pool_id} is used up{until}"))
                    });
                } else {
                    let reserved = res_state.active_units;
                    let spendable = (available - reserved - pool_decl.protected_reserve).max(0.0);
                    let allowed = order.units.is_finite()
                        && order.units > 0.0
                        && available - reserved - order.units >= pool_decl.protected_reserve - 1e-9;
                    let reason = (!allowed).then(|| {
                        let of = |n| amount(n, &pool_decl.unit);
                        let until = until(resets_at, now_secs);
                        let mut said = format!("{pool_id} has {} left{until}", of(available));
                        if reserved > 0.0 {
                            said.push_str(&format!(", {} of it for orders that run", of(reserved)));
                        }
                        let kept = pool_decl.protected_reserve;
                        said.push_str(&format!(", and {} is kept back", of(kept)));
                        // Enough by the look of it: then it is the size of an order that decides.
                        if available - reserved > kept {
                            said.push_str(&format!(" (an order counts for {})", of(order.units)));
                        }
                        said
                    });
                    if !allowed {
                        note_reset(resets_at, now_secs, &mut resets, &mut reset_unsaid);
                        let why = reason.clone().unwrap_or_default();
                        blocked.get_or_insert((Hurdle::UsedUp, why));
                    }
                    plans.push(SlotPlan {
                        pool: pool_id.clone(),
                        units: order.units,
                        holder: order.holder.clone(),
                        available,
                        reserved,
                        protected_reserve: pool_decl.protected_reserve,
                        spendable,
                        allowed,
                        reason,
                    });
                }
            }
        }
    }

    // Check active per-offer exhaustion (AFTER unknown capacity check so unknown > exhausted).
    if !blocked_by_unknown && let Some(ex) = snapshot.offer_exhausted(&offer_key, now_secs) {
        let reset_s = caio::time::format_rfc3339(ex.until_epoch);
        resets.push((ex.until_epoch, reset_s.clone()));
        blocked.get_or_insert_with(|| {
            let why = format!(
                "its provider turned the last order down ({}); nothing is sent there until {reset_s}",
                ex.reason
            );
            (Hurdle::UsedUp, why)
        });
    }

    // Check kind-specific meter floors across the offer's observed pools.
    if !blocked_by_unknown {
        for floor in &offer.floors {
            if floor.kind != "*" && floor.kind != order.kind {
                continue;
            }
            let mut min_win: Option<(f64, Option<&str>, &str)> = None;
            for pool_id in &offer.quota_pools {
                if let Some(o) = obs_by_pool.get(pool_id.as_str()).copied() {
                    for w in &o.windows {
                        if w.meter == Some(floor.meter)
                            && let Some(left) = w.left
                            && left.is_finite()
                            && left >= 0.0
                        {
                            match min_win {
                                None => {
                                    min_win =
                                        Some((left, w.resets_at.as_deref(), pool_id.as_str()));
                                }
                                Some((prev, _, _)) if left < prev => {
                                    min_win =
                                        Some((left, w.resets_at.as_deref(), pool_id.as_str()));
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            match min_win {
                None => {
                    blocked_by_unknown = true;
                    let why = format!(
                        "the reading of its plan names nothing for `{}`, and {} looks at that",
                        floor.meter, order.kind
                    );
                    blocked = Some((Hurdle::Unread, why));
                    break;
                }
                Some((left, resets_at, pool_id)) if left <= floor.min_percent => {
                    note_reset(resets_at, now_secs, &mut resets, &mut reset_unsaid);
                    blocked.get_or_insert_with(|| {
                        let why = format!(
                            "{pool_id} has {} left for `{}`{}, and {} gets the plan only above {}%",
                            amount(left, "percent"),
                            floor.meter,
                            until(resets_at, now_secs),
                            order.kind,
                            floor.min_percent
                        );
                        (Hurdle::UsedUp, why)
                    });
                }
                Some(_) => {}
            }
        }
    }

    // Busy lanes are looked at last: a quota that is also used up keeps its reset time, and
    // only an offer blocked by nothing else waits for a lane. Unknown capacity wins over both.
    if blocked.is_none() && snapshot.is_offer_busy(&offer_key, offer.lanes) {
        let why = format!(
            "it is busy: it takes {} at a time, and {} run",
            offer.lanes,
            snapshot.offer_lane_count(&offer_key)
        );
        blocked = Some((Hurdle::Busy, why));
    }

    // The offer is back when the last of its blocks is gone; unknown if one has no time.
    let resets = match resets.into_iter().max_by_key(|(ep, _)| *ep) {
        Some(last) if !blocked_by_unknown && !reset_unsaid => vec![last],
        _ => Vec::new(),
    };

    Ok(OfferPoolEval {
        plans,
        blocked,
        blocked_by_unknown,
        resets,
    })
}

/// Match a single target `(account, model, optional access)` offer under the exact same
/// fail-closed eligibility, zone, multi-pool, observation-age, and protected-reserve rules as
/// [`match_order`]. Used by `cai test run`, so that a test is admitted the same way as a `cai job`.
#[allow(clippy::too_many_arguments)]
pub fn match_target_offer(
    catalog: &Catalog,
    account: &str,
    model: &str,
    access: Option<&str>,
    order: &Order,
    observations: &[PoolObservation],
    ledger: &Ledger,
    now_secs: u64,
) -> Result<MatchPlan> {
    match_target(
        catalog,
        account,
        model,
        access,
        order,
        &mut Given(observations),
        ledger,
        &|| now_secs,
    )
}

/// As [`match_target_offer`], for a caller about to start the offer: `site` says whether it can
/// be used here, and is asked for the readings of its pools only.
#[allow(clippy::too_many_arguments)]
pub fn match_target(
    catalog: &Catalog,
    account: &str,
    model: &str,
    access: Option<&str>,
    order: &Order,
    site: &mut dyn Site,
    ledger: &Ledger,
    clock: &dyn Fn() -> u64,
) -> Result<MatchPlan> {
    let tier = order.tier.clone().unwrap_or_else(|| "eval".into());
    // Nothing can be taken, and this is why.
    let refused = |hurdle: Hurdle, reason: String, decision: Decision| MatchPlan {
        order: order.clone(),
        resolved_tier: tier.clone(),
        eligible_offers: Vec::new(),
        skipped: vec![SkippedOffer {
            account: account.to_owned(),
            model: model.to_owned(),
            tier: tier.clone(),
            hurdle,
            reason,
        }],
        free_again_at: match &decision {
            Decision::Wait {
                earliest_reset_at, ..
            } => earliest_reset_at.clone(),
            _ => None,
        },
        decision,
        chosen_offer: None,
        planned_slot: None,
        planned_slots: Vec::new(),
    };
    let none =
        |hurdle, reason: String| refused(hurdle, reason.clone(), Decision::NoEligible { reason });
    // The job names the account, so one that is off serves it too.
    // Without a named access, one that can run comes before one that cannot, and one that has the
    // tools the order needs before one that has none.
    let Some(offer) = catalog
        .named_offers()
        .into_iter()
        .filter(|o| {
            o.account == account && o.model == model && access.is_none_or(|a| o.access_id == a)
        })
        .min_by_key(|o| (!o.runnable, order.tools && !o.tools))
    else {
        let reason = if catalog.is_model_disallowed(account, model) {
            NOT_ALLOWED.to_owned()
        } else {
            format!("the settings name no way to {account}/{model}")
        };
        return Ok(none(Hurdle::NotHere, reason));
    };

    if let Some((hurdle, reason)) =
        static_reject_reason(&offer, order, order.tools, order.min_context_tokens)
    {
        return Ok(none(hurdle, reason));
    }

    if offer.quota_pools.is_empty() {
        return Ok(none(Hurdle::NotHere, NO_POOL.to_owned()));
    }

    if let Some(reason) = site.refuses(&offer) {
        return Ok(none(Hurdle::NotHere, reason));
    }

    let readings = site.readings(&offer.quota_pools)?;
    let obs_by_pool: HashMap<&str, &PoolObservation> =
        readings.iter().map(|o| (o.pool.as_str(), o)).collect();
    let snapshot = ledger.snapshot_readonly()?;
    let mut eval = evaluate_offer_pools(catalog, &offer, order, &obs_by_pool, &snapshot, clock())?;

    if let Some((hurdle, reason)) = eval.blocked {
        eval.resets.sort_by_key(|(ep, _)| *ep);
        let earliest_reset_at = eval.resets.first().map(|(_, s)| s.clone());
        let decision = if eval.blocked_by_unknown {
            Decision::NoEligible {
                reason: reason.clone(),
            }
        } else {
            Decision::Wait {
                tier: tier.clone(),
                earliest_reset_at,
                reason: reason.clone(),
            }
        };
        return Ok(refused(hurdle, reason, decision));
    }

    let pools: Vec<String> = eval.plans.iter().map(|p| p.pool.clone()).collect();
    let pool = pools.first().cloned();
    let planned_slot = eval.plans.first().cloned();
    Ok(MatchPlan {
        order: order.clone(),
        resolved_tier: tier.clone(),
        eligible_offers: vec![offer.clone()],
        skipped: Vec::new(),
        free_again_at: None,
        decision: Decision::Take {
            tier,
            account: offer.account.clone(),
            model: offer.model.clone(),
            pool,
            pools,
        },
        chosen_offer: Some(offer),
        planned_slot,
        planned_slots: eval.plans,
    })
}

pub fn offer_key_of(offer: &Offer) -> String {
    format!("{}/{}/{}", offer.account, offer.model, offer.access_id)
}

/// What a model is taken to read at once where its sheet does not say: less than any model on
/// offer, and enough for an ordinary order. Taken as "too little", one missing number would send
/// every order past a free model, on to one that costs money.
const ASSUMED_CONTEXT_TOKENS: u64 = 64_000;

fn static_reject_reason(
    offer: &Offer,
    order: &Order,
    needs_tools: bool,
    min_ctx: Option<u64>,
) -> Option<(Hurdle, String)> {
    let unfit = |why: String| Some((Hurdle::Unfit, why));
    // Review-only is declared data (access/account `review_only`), never a hardcoded account:
    // never for builds, only reviewer orders (--not-maker).
    if offer.review_only && order.not_maker.is_none() {
        return unfit("it only reviews, and this order names no maker to review".into());
    }
    if order.runnable_only && !offer.runnable {
        return Some((
            Hurdle::NotHere,
            "it cannot be started from this machine".into(),
        ));
    }
    if !offer.zones.contains(&order.zone) {
        return unfit(format!("it may not see {} material", order.zone));
    }
    if !order.price_limit.allows(offer) {
        let why = match &order.price_limit {
            PriceLimit::NothingExtra => format!("it costs extra ({})", offer.price_label),
            limit => format!(
                "its price ({}) is over the limit ({limit})",
                offer.price_label
            ),
        };
        return unfit(why);
    }
    if needs_tools && !offer.tools {
        return unfit(
            "it has no tools to open or write files with, and the order needs them".into(),
        );
    }
    if let Some(kind) = order
        .inputs
        .iter()
        .find(|kind| !offer.inputs.contains(kind))
    {
        return unfit(format!(
            "nothing says that it can read an input of kind {kind}"
        ));
    }
    if let Some(min) = min_ctx {
        let have = offer.context_tokens.unwrap_or(ASSUMED_CONTEXT_TOKENS);
        if have < min {
            let known = match offer.context_tokens {
                Some(_) => "",
                None => " (assumed, for its sheet does not say)",
            };
            return unfit(format!(
                "it reads {have} tokens at once{known}, and the order needs {min}"
            ));
        }
    }
    // A pool that picks the model itself cannot promise whose it will be.
    let excluded = order.not_maker.iter().chain(&order.exclude_makers);
    for maker in excluded {
        if offer.routed_maker {
            return unfit(format!(
                "whose model answers there is not known beforehand, and {maker} is excluded"
            ));
        }
        if offer.maker.eq_ignore_ascii_case(maker)
            || offer
                .possible_makers
                .iter()
                .any(|possible| possible.eq_ignore_ascii_case(maker))
        {
            return unfit(format!("its maker {} is excluded", offer.maker));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_NOW: u64 = 1_797_796_800; // 2026-12-20T20:00:00Z

    const SYNTH_GOOGLE_VENDOR: &str = r#"
title = "Google AI plan (synthetic)"
[[access]]
id = "agy-cli"
lanes = 4
path = "h"
tools = true
output = "text"
timeout_secs = 1800
argv = ["agy", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "gemini-4-neon-high"
maker = "google"
context_tokens = 1000000
access = ["agy-cli"]
quota_group = "gemini"
[[models]]
id = "gemini-4-hydrogen-low"
maker = "google"
context_tokens = 1000000
access = ["agy-cli"]
quota_group = "gemini"
[[models]]
id = "claude-sonnet-5-5-low"
maker = "anthropic"
context_tokens = 200000
access = ["agy-cli"]
quota_group = "claude-and-gpt"
[[models]]
id = "claude-opus-5-5-high"
maker = "anthropic"
context_tokens = 200000
access = ["agy-cli"]
quota_group = "claude-and-gpt"
"#;

    const SYNTH_GOOGLE_PILOT_VENDOR: &str = r#"
title = "Google pilot (synthetic)"
[[access]]
id = "opencode-pilot"
lanes = 4
path = "h"
tools = true
output = "text"
timeout_secs = 1800
argv = ["opencode", "run", "-m", "google-ai-plan/{model}", "{brief_file}"]
brief_via = "file-arg"
[[models]]
id = "gemini-4-neon"
maker = "google"
context_tokens = 1000000
access = ["opencode-pilot"]
quota_group = "gemini"
"#;

    const SYNTH_GOOGLE_MAIN_ACCOUNT: &str = r#"
title = "Google AI plan (synthetic)"
vendor = "google"
form = "subscription"
zones = ["public", "private"]
enabled_access = ["agy-cli"]
[[pools]]
id = "google-main/gemini-models"
quota_groups = ["gemini"]
shared_with = ["google-pilot"]
unit = "percent"
capacity = 100.0
lanes = 4
protected_reserve = 15.0
[[pools]]
id = "google-main/claude-and-gpt"
quota_groups = ["claude-and-gpt"]
unit = "percent"
capacity = 100.0
lanes = 4
protected_reserve = 10.0
"#;

    const SYNTH_GOOGLE_PILOT_ACCOUNT: &str = r#"
title = "Google pilot (synthetic)"
vendor = "google-pilot"
form = "subscription"
zones = ["public", "private"]
enabled_access = ["opencode-pilot"]
[[pools]]
id = "google-pilot/plan"
quota_groups = ["gemini"]
unit = "percent"
capacity = 100.0
protected_reserve = 15.0
lanes = 4
"#;

    fn repo_catalog() -> Catalog {
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        std::fs::write(
            v.join("freellmapi.toml"),
            r#"
title = "FreeLLMAPI pool (synthetic)"
[[access]]
id = "claude-fla"
lanes = 1
path = "h"
tools = true
output = "claude-json"
timeout_secs = 900
argv = ["claude-fla", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "auto"
maker = "routed"
possible_makers = ["any"]
context_tokens = 128000
access = ["claude-fla"]
"#,
        )
        .unwrap();
        std::fs::write(
            v.join("local.toml"),
            r#"
title = "Local inference (synthetic)"
[[access]]
id = "local-openai"
path = "r"
tools = false
output = "text"
timeout_secs = 600
endpoint = "to be declared"
[[models]]
id = "local-default"
maker = "local"
context_tokens = 32768
access = ["local-openai"]
"#,
        )
        .unwrap();
        std::fs::write(
            v.join("opencode-go.toml"),
            r#"
title = "OpenCode Go (synthetic)"
[[access]]
id = "claude-go"
lanes = 4
path = "h"
tools = true
output = "claude-json"
timeout_secs = 1800
argv = ["claude-go", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "deepseek-v4.1-flash"
maker = "deepseek"
context_tokens = 128000
access = ["claude-go"]
"#,
        )
        .unwrap();
        std::fs::write(
            v.join("anthropic.toml"),
            r#"
title = "Anthropic (synthetic)"
[[access]]
id = "claude-cli"
path = "h"
tools = true
output = "claude-json"
timeout_secs = 1800
argv = ["claude", "--model", "{model}"]
brief_via = "stdin"
[[access]]
id = "claude-notebook-ssh"
lanes = 1
path = "h"
tools = true
output = "claude-json"
timeout_secs = 1800
argv = ["ssh", "notebook-host", "claude", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "haiku"
maker = "anthropic"
context_tokens = 200000
access = ["claude-cli", "claude-notebook-ssh"]
quota_group = "claude"
[[models]]
id = "sonnet"
maker = "anthropic"
context_tokens = 200000
access = ["claude-cli", "claude-notebook-ssh"]
quota_group = "claude"
[[models]]
id = "opus"
maker = "anthropic"
context_tokens = 200000
access = ["claude-cli", "claude-notebook-ssh"]
quota_group = "claude"
"#,
        )
        .unwrap();
        std::fs::write(v.join("google.toml"), SYNTH_GOOGLE_VENDOR).unwrap();
        std::fs::write(v.join("google-pilot.toml"), SYNTH_GOOGLE_PILOT_VENDOR).unwrap();
        std::fs::write(
            v.join("openai.toml"),
            r#"
title = "OpenAI Codex (synthetic)"
[[access]]
id = "codex-cli"
path = "h"
tools = true
output = "text"
timeout_secs = 1800
argv = ["codex", "exec", "-m", "{model}", "-"]
brief_via = "stdin"
[[models]]
id = "gpt-6.3-astra"
maker = "openai"
context_tokens = 200000
access = ["codex-cli"]
quota_group = "codex"
"#,
        )
        .unwrap();

        std::fs::write(
            a.join("freellmapi-main.toml"),
            r#"
title = "FreeLLMAPI fleet pool (synthetic)"
vendor = "freellmapi"
form = "free"
zones = ["public"]
enabled_access = ["claude-fla"]
[[pools]]
id = "freellmapi-main/fleet"
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
lanes = 1
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("local-main.toml"),
            r#"
title = "Local GPU runtime (synthetic)"
vendor = "local"
form = "free"
zones = ["public", "private", "confidential"]
enabled_access = ["local-openai"]
[[pools]]
id = "local-main/gpu"
unit = "slots"
capacity = 1.0
protected_reserve = 0.0
unmetered = true
lanes = 1
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("opencode-go-main.toml"),
            r#"
title = "OpenCode Go (synthetic)"
vendor = "opencode-go"
form = "subscription"
zones = ["public"]
enabled_access = ["claude-go"]
[[pools]]
id = "opencode-go-main/plan"
unit = "percent"
capacity = 100.0
lanes = 4
protected_reserve = 0.0
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("claude-notebook.toml"),
            r#"
title = "Claude notebook (synthetic)"
vendor = "anthropic"
form = "subscription"
zones = ["public", "private"]
enabled_access = ["claude-notebook-ssh"]
[[pools]]
id = "claude-notebook/session"
unit = "percent"
capacity = 100.0
lanes = 1
protected_reserve = 20.0
"#,
        )
        .unwrap();
        std::fs::write(a.join("google-pilot.toml"), SYNTH_GOOGLE_PILOT_ACCOUNT).unwrap();
        std::fs::write(a.join("google-main.toml"), SYNTH_GOOGLE_MAIN_ACCOUNT).unwrap();
        std::fs::write(
            a.join("codex-main.toml"),
            r#"
title = "Codex main (synthetic)"
vendor = "openai"
form = "subscription"
zones = ["public", "private"]
enabled_access = ["codex-cli"]
review_only = true
[[pools]]
id = "codex-main/session"
unit = "percent"
capacity = 100.0
lanes = 1
protected_reserve = 20.0
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("claude-main.toml"),
            r#"
title = "Claude main (synthetic)"
vendor = "anthropic"
form = "subscription"
zones = ["public", "private"]
enabled_access = ["claude-cli"]
[[pools]]
id = "claude-main/session"
unit = "percent"
capacity = 100.0
lanes = 1
protected_reserve = 25.0
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("p/order.toml"),
            r#"
account_order = [
    "freellmapi-main",
    "local-main",
    "opencode-go-main",
    "claude-notebook",
    "google-pilot",
    "google-main",
    "codex-main",
    "claude-main",
]
"#,
        )
        .unwrap();
        std::fs::write(
            p.join("planning.toml"),
            r#"
kind = "planning"
default_tier = "standard"
[[tiers]]
id = "standard"
[tiers.settings]
tools = false
timeout_secs = 1800
[[tiers.candidates]]
account = "freellmapi-main"
model = "auto"
[[tiers.candidates]]
account = "local-main"
model = "local-default"
[[tiers.candidates]]
account = "opencode-go-main"
model = "deepseek-v4.1-flash"
[[tiers.candidates]]
account = "claude-notebook"
model = "opus"
[[tiers.candidates]]
account = "google-main"
model = "gemini-4-neon-high"
[[tiers.candidates]]
account = "google-main"
model = "claude-opus-5-5-high"
[[tiers.candidates]]
account = "claude-main"
model = "opus"
"#,
        )
        .unwrap();
        std::fs::write(
            p.join("code-review.toml"),
            r#"
kind = "code-review"
default_tier = "standard"
[[tiers]]
id = "standard"
[tiers.settings]
tools = true
timeout_secs = 1800
[[tiers.candidates]]
account = "freellmapi-main"
model = "auto"
[[tiers.candidates]]
account = "opencode-go-main"
model = "deepseek-v4.1-flash"
[[tiers.candidates]]
account = "claude-notebook"
model = "sonnet"
[[tiers.candidates]]
account = "google-pilot"
model = "gemini-4-neon"
[[tiers.candidates]]
account = "google-main"
model = "gemini-4-neon-high"
[[tiers.candidates]]
account = "claude-main"
model = "sonnet"
[[tiers]]
id = "deep"
[tiers.settings]
tools = true
timeout_secs = 1800
[[tiers.candidates]]
account = "google-main"
model = "gemini-4-neon-high"
[[tiers.candidates]]
account = "google-main"
model = "claude-opus-5-5-high"
[[tiers.candidates]]
account = "codex-main"
model = "gpt-6.3-astra"
[[tiers.candidates]]
account = "claude-main"
model = "opus"
"#,
        )
        .unwrap();
        std::fs::write(
            p.join("agentic-coding.toml"),
            r#"
kind = "agentic-coding"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
tools = true
timeout_secs = 900
[[tiers.candidates]]
account = "freellmapi-main"
model = "auto"
[[tiers.candidates]]
account = "local-main"
model = "local-default"
[[tiers.candidates]]
account = "opencode-go-main"
model = "deepseek-v4.1-flash"
[[tiers.candidates]]
account = "claude-notebook"
model = "haiku"
[[tiers.candidates]]
account = "google-main"
model = "gemini-4-hydrogen-low"
[[tiers.candidates]]
account = "claude-main"
model = "haiku"
[[tiers]]
id = "standard"
[tiers.settings]
tools = true
timeout_secs = 1800
[[tiers.candidates]]
account = "google-main"
model = "claude-sonnet-5-5-low"
[[tiers.candidates]]
account = "claude-main"
model = "sonnet"
"#,
        )
        .unwrap();

        Catalog::load(&v, &a, &dir.path().join("p")).unwrap()
    }

    fn base_order(kind: &str) -> Order {
        Order {
            kind: kind.into(),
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

    fn fresh_obs(pool: &str, left: f64, resets_at: Option<&str>) -> PoolObservation {
        PoolObservation {
            account: pool.split('/').next().unwrap_or("acc").into(),
            vendor: "v".into(),
            pool: pool.into(),
            unit: "percent".into(),
            capacity: 100.0,
            protected_reserve: 0.0,
            left: Some(left),
            resets_at: resets_at.map(str::to_owned),
            observed_at: caio::time::format_rfc3339(TEST_NOW),
            age_secs: 0,
            source: "mock".into(),
            status: ObservationStatus::Ok,
            windows: vec![],
            error: None,
        }
    }

    fn all_repo_fresh_obs() -> Vec<PoolObservation> {
        vec![
            fresh_obs("opencode-go-main/plan", 80.0, None),
            fresh_obs("google-main/gemini-models", 90.0, None),
            fresh_obs("google-main/claude-and-gpt", 90.0, None),
            fresh_obs("codex-main/session", 80.0, None),
            fresh_obs("claude-main/session", 80.0, None),
        ]
    }

    #[test]
    fn repo_data_loads_and_fixes_design_order_and_local() {
        let cat = repo_catalog();
        let planning = cat
            .offers_for_profile(Some("planning"), Some("standard"))
            .unwrap();
        assert_eq!(planning[0].account, "freellmapi-main");
        assert!(planning.iter().any(|o| o.account == "opencode-go-main"));
        assert!(planning.iter().any(|o| o.account == "local-main"));

        let anthropic_accounts: Vec<_> = cat
            .accounts
            .values()
            .filter(|a| a.vendor == "anthropic")
            .map(|a| a.name.as_str())
            .collect();
        assert!(anthropic_accounts.len() >= 2, "{anthropic_accounts:?}");
    }

    #[test]
    fn exclude_maker_rejects_routed_pools() {
        let cat = repo_catalog();
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path().to_path_buf());
        let mut o = base_order("code-review");
        o.exclude_makers = vec!["anthropic".into()];
        let plan = match_order(&cat, &o, &all_repo_fresh_obs(), &ledger, TEST_NOW).unwrap();
        assert!(!plan.eligible_offers.iter().any(|of| of.routed_maker));
        assert_eq!(
            plan.chosen_offer.as_ref().unwrap().account,
            "opencode-go-main"
        );
    }

    #[test]
    fn price_zone_and_context_constraints_filter_offers() {
        let cat = repo_catalog();
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path().to_path_buf());
        let obs = all_repo_fresh_obs();

        let mut free_o = base_order("agentic-coding");
        free_o.price_limit = PriceLimit::FreeOnly;
        // Free pools are declared unmetered=true, so they match even with empty observations.
        let free_plan = match_order(&cat, &free_o, &[], &ledger, TEST_NOW).unwrap();
        assert!(!free_plan.eligible_offers.is_empty());
        assert!(
            free_plan
                .eligible_offers
                .iter()
                .all(|of| of.form == BillingForm::Free)
        );

        // `nothing-extra` allows exactly Free and Subscription, never Credits/Metered.
        // `IncludedOnly` would let Credits through, so it is not a substitute.
        let mut ne_offer = cat
            .derive_offers()
            .into_iter()
            .next()
            .expect("repo data has offers");
        ne_offer.form = BillingForm::Credits;
        assert!(PriceLimit::IncludedOnly.allows(&ne_offer));
        assert!(!PriceLimit::NothingExtra.allows(&ne_offer));
        ne_offer.form = BillingForm::Metered;
        assert!(!PriceLimit::NothingExtra.allows(&ne_offer));
        ne_offer.form = BillingForm::Free;
        assert!(PriceLimit::NothingExtra.allows(&ne_offer));
        ne_offer.form = BillingForm::Subscription;
        assert!(PriceLimit::NothingExtra.allows(&ne_offer));
        assert_eq!(
            PriceLimit::parse("nothing-extra").unwrap(),
            PriceLimit::NothingExtra
        );
        assert_eq!(PriceLimit::NothingExtra.to_string(), "nothing-extra");

        let mut priv_o = base_order("agentic-coding");
        priv_o.zone = Zone::Private;
        let priv_plan = match_order(&cat, &priv_o, &obs, &ledger, TEST_NOW).unwrap();
        assert_eq!(
            priv_plan.chosen_offer.as_ref().unwrap().account,
            "google-main"
        );

        let mut ctx_o = base_order("agentic-coding");
        ctx_o.min_context_tokens = Some(500_000);
        let ctx_plan = match_order(&cat, &ctx_o, &obs, &ledger, TEST_NOW).unwrap();
        assert_eq!(
            ctx_plan.chosen_offer.as_ref().unwrap().account,
            "google-main"
        );
    }

    #[test]
    fn failed_or_stale_observation_fails_closed_except_unmetered() {
        // Finding 4 regression: stale (> max_age) or failed observations mean capacity UNKNOWN
        // and match NO offer except unmetered pools.
        let cat = repo_catalog();
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path().to_path_buf());

        let mut failed = fresh_obs("google-main/gemini-models", 0.0, None);
        failed.status = ObservationStatus::Error;
        failed.left = None;

        let mut stale = fresh_obs("claude-main/session", 90.0, None);
        stale.observed_at = caio::time::format_rfc3339(TEST_NOW - 1200); // 20 min > 15 min default
        stale.age_secs = 1200;

        let mut priv_o = base_order("agentic-coding");
        priv_o.zone = Zone::Private;
        let plan = match_order(&cat, &priv_o, &[failed, stale], &ledger, TEST_NOW).unwrap();
        assert!(
            plan.chosen_offer.is_none(),
            "expected no chosen offer when metered pools are failed/stale, got {:?}",
            plan.chosen_offer
        );
        assert!(plan.eligible_offers.is_empty());
        assert!(matches!(plan.decision, Decision::NoEligible { .. }));
        assert!(plan.skipped.iter().any(|s| s.hurdle == Hurdle::Unread));

        // Public order still matches unmetered free pools even when metered pools fail/are missing!
        let pub_o = base_order("agentic-coding");
        let pub_plan = match_order(&cat, &pub_o, &[], &ledger, TEST_NOW).unwrap();
        assert_eq!(
            pub_plan.chosen_offer.as_ref().unwrap().account,
            "freellmapi-main"
        );
    }

    #[test]
    fn order_types_handle_wait_and_deadline_upgrade() {
        let cat = repo_catalog();
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path().to_path_buf());
        let obs = vec![
            fresh_obs(
                "google-main/gemini-models",
                0.0,
                Some("2026-12-20T22:00:00Z"),
            ),
            fresh_obs(
                "google-main/claude-and-gpt",
                80.0,
                Some("2026-12-27T00:00:00Z"),
            ),
            fresh_obs("claude-main/session", 80.0, Some("2026-12-20T23:00:00Z")),
        ];
        let mut wait_o = base_order("agentic-coding");
        wait_o.zone = Zone::Private;
        wait_o.order_type = OrderType::ThisTierWait;
        wait_o.tier = Some("fast".into());
        let wplan = match_order(&cat, &wait_o, &obs, &ledger, TEST_NOW).unwrap();
        // Fast tier still has claude-main/haiku available when gemini-models is 0.
        assert!(matches!(wplan.decision, Decision::Take { .. }));

        // Exhaust claude-main as well so fast tier has zero available slots.
        let obs2 = vec![
            fresh_obs(
                "google-main/gemini-models",
                0.0,
                Some("2026-12-20T22:00:00Z"),
            ),
            fresh_obs(
                "google-main/claude-and-gpt",
                80.0,
                Some("2026-12-27T00:00:00Z"),
            ),
            fresh_obs(
                "claude-main/session",
                10.0, // below protected_reserve=25
                Some("2026-12-20T23:00:00Z"),
            ),
        ];
        let wplan2 = match_order(&cat, &wait_o, &obs2, &ledger, TEST_NOW).unwrap();
        assert!(
            matches!(wplan2.decision, Decision::Wait { .. }),
            "{:?}",
            wplan2.decision
        );

        // Deadline after reset -> wait.
        let mut d_wait = wait_o.clone();
        d_wait.order_type = OrderType::DeadlineThenUpgrade;
        d_wait.deadline = Some("2026-12-20T23:30:00Z".into());
        let dw_plan = match_order(&cat, &d_wait, &obs2, &ledger, TEST_NOW).unwrap();
        assert!(
            matches!(dw_plan.decision, Decision::Wait { .. }),
            "{:?}",
            dw_plan.decision
        );

        // Deadline before reset -> upgrade to standard tier (google-main/claude-sonnet-5-5-low).
        let mut d_up = d_wait;
        d_up.deadline = Some("2026-12-20T21:00:00Z".into());
        let du_plan = match_order(&cat, &d_up, &obs2, &ledger, TEST_NOW).unwrap();
        assert!(
            matches!(du_plan.decision, Decision::Upgrade { ref to_tier, .. } if to_tier == "standard"),
            "{:?}",
            du_plan.decision
        );
    }

    #[test]
    fn shared_pools_multi_pool_checks_and_unmatched_quota_group_fail_closed() {
        // Finding 8 regression:
        // 1. `shared_with` attaches shared pools to other accounts.
        // 2. Multi-pool offers check ALL pools, not only the first.
        // 3. Unmatched `quota_group` results in empty pools and NEVER matches.
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        std::fs::write(
            v.join("v.toml"),
            r#"
title = "V"
[[access]]
id = "a1"
path = "h"
timeout_secs = 600
argv = ["true", "{model}"]
[[models]]
id = "m-multi"
maker = "mk"
access = ["a1"]
quota_group = "g1"
[[models]]
id = "m-unmatched"
maker = "mk"
access = ["a1"]
quota_group = "missing-group"
"#,
        )
        .unwrap();

        std::fs::write(
            a.join("owner.toml"),
            r#"
title = "Owner"
vendor = "v"
form = "subscription"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "shared/global"
unit = "percent"
capacity = 100.0
protected_reserve = 20.0
shared_with = ["member"]
"#,
        )
        .unwrap();

        std::fs::write(
            a.join("member.toml"),
            r#"
title = "Member"
vendor = "v"
form = "subscription"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "member/local-g1"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 10.0
"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join("p/order.toml"),
            "account_order = [\"owner\", \"member\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("act.toml"),
            r#"
kind = "act"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "member"
model = "m-multi"
[[tiers]]
id = "unmatched"
[tiers.settings]
[[tiers.candidates]]
account = "member"
model = "m-unmatched"
"#,
        )
        .unwrap();

        let cat = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let fast_offers = cat.offers_for_profile(Some("act"), Some("fast")).unwrap();
        assert_eq!(
            fast_offers[0].quota_pools,
            vec!["member/local-g1".to_string(), "shared/global".to_string()]
        );

        let ledger = Ledger::new(dir.path().join("state"));
        let mut ord = base_order("act");
        ord.tier = Some("fast".into());
        ord.order_type = OrderType::ThisTierWait;

        // First pool ok (90%), second (shared) pool exhausted (0%) -> MUST block!
        let obs_blocked = vec![
            fresh_obs("member/local-g1", 90.0, None),
            fresh_obs("shared/global", 0.0, Some("2026-12-20T22:00:00Z")),
        ];
        let plan_blocked = match_order(&cat, &ord, &obs_blocked, &ledger, TEST_NOW).unwrap();
        assert!(plan_blocked.chosen_offer.is_none());
        assert!(matches!(plan_blocked.decision, Decision::Wait { .. }));

        // Both pools healthy -> matches and plans BOTH slots!
        let obs_ok = vec![
            fresh_obs("member/local-g1", 90.0, None),
            fresh_obs("shared/global", 80.0, None),
        ];
        let plan_ok = match_order(&cat, &ord, &obs_ok, &ledger, TEST_NOW).unwrap();
        assert_eq!(plan_ok.planned_slots.len(), 2);
        assert_eq!(plan_ok.planned_slots[0].pool, "member/local-g1");
        assert_eq!(plan_ok.planned_slots[1].pool, "shared/global");

        // Unmatched quota_group -> empty pools on `owner` without catch-all? Note `shared/global`
        // has empty quota_groups so it matches `m-unmatched`; test an account with NO catch-all.
        std::fs::write(
            a.join("owner.toml"),
            r#"
title = "Owner"
vendor = "v"
form = "subscription"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "shared/global"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 20.0
shared_with = ["member"]
"#,
        )
        .unwrap();
        let cat2 = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let mut ord_unmatched = base_order("act");
        ord_unmatched.tier = Some("unmatched".into());
        ord_unmatched.order_type = OrderType::ThisTierWait;
        let plan_unmatched =
            match_order(&cat2, &ord_unmatched, &obs_ok, &ledger, TEST_NOW).unwrap();
        assert!(plan_unmatched.chosen_offer.is_none());
        assert!(
            plan_unmatched
                .skipped
                .iter()
                .any(|s| s.hurdle == Hurdle::NotHere && s.reason == NO_POOL)
        );
    }

    #[test]
    fn profile_derivation_enforces_models_allow_and_tier_only_filter_works() {
        // Finding 9 regression:
        // 1. Account `models_allow` must filter profile-derived offers and matching.
        // 2. `offers_for_profile(None, Some(tier))` must filter by tier and error on unknown tier.
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        std::fs::write(
            v.join("v.toml"),
            r#"
title = "V"
[[access]]
id = "a1"
path = "h"
timeout_secs = 600
argv = ["true", "{model}"]
[[models]]
id = "allowed-m"
maker = "mk"
access = ["a1"]
[[models]]
id = "blocked-m"
maker = "mk"
access = ["a1"]
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("acc.toml"),
            r#"
title = "Acc"
vendor = "v"
form = "free"
zones = ["public"]
enabled_access = ["a1"]
models_allow = ["allowed-m"]
[[pools]]
id = "acc/pool"
unmetered = true
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("p/order.toml"),
            "account_order = [\"acc\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("act.toml"),
            r#"
kind = "act"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "acc"
model = "blocked-m"
[[tiers.candidates]]
account = "acc"
model = "allowed-m"
[[tiers]]
id = "deep"
[tiers.settings]
[[tiers.candidates]]
account = "acc"
model = "allowed-m"
"#,
        )
        .unwrap();

        let cat = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let fast = cat.offers_for_profile(Some("act"), Some("fast")).unwrap();
        assert_eq!(fast.len(), 1);
        assert_eq!(fast[0].model, "allowed-m");

        // Matching must skip `blocked-m` and select `allowed-m`.
        let ledger = Ledger::new(dir.path().join("state"));
        let plan = match_order(&cat, &base_order("act"), &[], &ledger, TEST_NOW).unwrap();
        assert_eq!(plan.chosen_offer.as_ref().unwrap().model, "allowed-m");
        assert!(
            plan.skipped
                .iter()
                .any(|s| s.model == "blocked-m" && s.reason == NOT_ALLOWED)
        );

        // `offers_for_profile(None, Some("deep"))` must return only tier "deep" offers.
        let deep_only = cat.offers_for_profile(None, Some("deep")).unwrap();
        assert_eq!(deep_only.len(), 1);
        assert_eq!(deep_only[0].tier.as_deref(), Some("deep"));

        // Unknown tier without kind must error (not silently ignore `--tier`).
        assert!(cat.offers_for_profile(None, Some("nonexistent")).is_err());
    }

    #[test]
    fn not_maker_rejects_same_maker_and_routed() {
        let cat = repo_catalog();
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(dir.path().to_path_buf());
        let mut o = base_order("code-review");
        o.not_maker = Some("anthropic".into());
        let plan = match_order(&cat, &o, &all_repo_fresh_obs(), &ledger, TEST_NOW).unwrap();
        assert!(
            !plan.eligible_offers.iter().any(|of| of.routed_maker),
            "{plan:?}"
        );
        assert!(
            !plan
                .eligible_offers
                .iter()
                .any(|of| of.maker.eq_ignore_ascii_case("anthropic")),
            "{plan:?}"
        );
        // Astra must never appear for a build order (no --not-maker).
        let mut b = base_order("agentic-coding");
        let bplan = match_order(&cat, &b, &all_repo_fresh_obs(), &ledger, TEST_NOW).unwrap();
        assert!(
            !bplan
                .eligible_offers
                .iter()
                .any(|of| of.account == "codex-main")
        );
        // Reviewer order on the kind that declares Astra, excluding a different maker so
        // Astra's maker (openai) passes: becomes eligible (data-driven review_only).
        b.kind = "code-review".into();
        b.not_maker = Some("google".into());
        let breviewer = match_order(&cat, &b, &all_repo_fresh_obs(), &ledger, TEST_NOW).unwrap();
        assert!(
            breviewer
                .eligible_offers
                .iter()
                .any(|of| of.account == "codex-main"),
            "codex-main must be eligible for a reviewer order: {breviewer:?}"
        );
    }

    #[test]
    fn rejects_brief_placeholder_in_argv() {
        let err = crate::data::validate_argv_template(
            &["tool".into(), "-p".into(), "{brief}".into()],
            crate::data::BriefVia::Stdin,
            "test",
        )
        .unwrap_err();
        assert!(err.to_string().contains("forbidden placeholder"), "{err}");
    }

    #[test]
    fn matching_writes_nothing_and_takes_off_what_a_dead_holder_left() {
        let cat = repo_catalog();
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let ledger = Ledger::new(state.clone());
        let pool = "google-main/gemini-models";
        let obs = vec![fresh_obs(pool, 90.0, None)];
        ledger.publish_observations(&obs).unwrap();
        let files = ["slots.json", "observe-cache.json"].map(|name| state.join(name));
        let read = || {
            files
                .each_ref()
                .map(|f| std::fs::read_to_string(f).unwrap())
        };

        let mut o = base_order("agentic-coding");
        o.zone = Zone::Private;
        o.tier = Some("fast".into());
        o.order_type = OrderType::ThisTierWait;
        let free = 90.0 - cat.pool_decl(pool).unwrap().1.protected_reserve;
        for (units, fits) in [(free - o.units, true), (free, false)] {
            // The slot of a process that is gone. It drew from the plan, and nobody knows how much.
            let slots = serde_json::json!({
                "next_seq": 1,
                "reservations": [{
                    "id": "res-dead-1",
                    "pool": pool,
                    "units": units,
                    "holder": "dead-worker",
                    "pid": 99999999,
                    "proc_start_time": 1,
                    "acquired_at": TEST_NOW - 10,
                    "offer_key": "google-main/gemini-4-hydrogen-low/agy-cli",
                    "lane_index": 0,
                    "order_id": "o-dead",
                    "attempt": 1
                }]
            });
            std::fs::write(&files[0], slots.to_string()).unwrap();
            let before = read();
            let plan = match_order(&cat, &o, &obs, &ledger, TEST_NOW).unwrap();
            assert_eq!(plan.chosen_offer.is_some(), fits, "{units}: {plan:?}");
            assert_eq!(read(), before);
        }
    }

    #[test]
    fn defect3_multi_pool_unknown_capacity_beats_busy_lanes_fail_closed() {
        // Review-2 Defect 3: on a multi-pool offer (`google-pilot`: `google-pilot/plan`
        // unmetered + `google-main/gemini-models` metered), if pool 2 is UNKNOWN while
        // all 4 lanes of the offer are busy, `ThisTierWait` MUST fail closed (`NoEligible`)
        // instead of returning `Decision::Wait`.
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        std::fs::write(v.join("google.toml"), SYNTH_GOOGLE_VENDOR).unwrap();
        std::fs::write(v.join("google-pilot.toml"), SYNTH_GOOGLE_PILOT_VENDOR).unwrap();
        std::fs::write(a.join("google-main.toml"), SYNTH_GOOGLE_MAIN_ACCOUNT).unwrap();
        std::fs::write(a.join("google-pilot.toml"), SYNTH_GOOGLE_PILOT_ACCOUNT).unwrap();
        std::fs::write(
            dir.path().join("p/order.toml"),
            "account_order = [\"google-pilot\", \"google-main\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("act.toml"),
            r#"
kind = "act"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "google-pilot"
model = "gemini-4-neon"
"#,
        )
        .unwrap();

        let cat = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let ledger = Ledger::new(state.clone());

        // Seed 4 live reservations holding all 4 lanes of google-pilot/gemini-4-neon/opencode-pilot
        // (using current live process identity with distinct order_ids).
        let proc = cais::HolderProcess::current().unwrap();
        let reservations: Vec<serde_json::Value> = (1..=4)
            .map(|i| {
                serde_json::json!({
                    "id": format!("res-live-{i}"),
                    "pool": "google-pilot/plan",
                    "units": 1.0,
                    "holder": format!("h-{i}"),
                    "pid": proc.pid,
                    "proc_start_time": proc.start_time,
                    "acquired_at": TEST_NOW,
                    "offer_key": "google-pilot/gemini-4-neon/opencode-pilot",
                    "lane_index": i - 1,
                    "order_id": format!("o-live-{i}"),
                    "attempt": 1
                })
            })
            .collect();
        std::fs::write(
            state.join("slots.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "next_seq": 5,
                "reservations": reservations
            }))
            .unwrap(),
        )
        .unwrap();

        // Pool 1 (`google-pilot/plan`) is KNOWN, pool 2 (`google-main/gemini-models`) is UNKNOWN,
        // and all 4 lanes of the offer are busy.
        let mut o = base_order("act");
        o.order_type = OrderType::ThisTierWait;
        let obs = vec![fresh_obs("google-pilot/plan", 90.0, None)];
        let plan = match_order(&cat, &o, &obs, &ledger, TEST_NOW).unwrap();
        assert!(
            matches!(plan.decision, Decision::NoEligible { .. }),
            "unknown capacity on pool 2 must fail closed as NoEligible, not Wait: {:?}",
            plan.decision
        );
    }

    #[test]
    fn busy_offer_semantics_wait_now_and_upgrade_agree_with_ledger() {
        // Ruling 2: when the requested tier's offer is busy (lanes full):
        // - `ThisTierWait` (`wait`) returns `Decision::Wait` (with earliest_reset_at = None)
        // - `NowAnyTier` (`now`) skips the busy offer to the next offer/tier
        // - `DeadlineThenUpgrade` (`upgrade`) steps up at once to a higher tier
        let dir = tempfile::tempdir().unwrap();
        let v = dir.path().join("v");
        let a = dir.path().join("a");
        let p = dir.path().join("p/kinds");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&p).unwrap();

        std::fs::write(
            v.join("vend.toml"),
            r#"
title = "V"
[[access]]
id = "a1"
path = "h"
lanes = 1
timeout_secs = 600
argv = ["true", "{model}"]
[[models]]
id = "m-fast"
maker = "mk1"
access = ["a1"]
[[models]]
id = "m-std"
maker = "mk2"
access = ["a1"]
"#,
        )
        .unwrap();
        std::fs::write(
            a.join("acc1.toml"),
            r#"
title = "A1"
vendor = "vend"
form = "free"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "acc1/pool"
unmetered = true
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("p/order.toml"),
            "account_order = [\"acc1\"]\n",
        )
        .unwrap();
        std::fs::write(
            p.join("act.toml"),
            r#"
kind = "act"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "acc1"
model = "m-fast"
[[tiers]]
id = "standard"
[tiers.settings]
[[tiers.candidates]]
account = "acc1"
model = "m-std"
"#,
        )
        .unwrap();

        let cat = Catalog::load(&v, &a, &dir.path().join("p")).unwrap();
        let ledger = Ledger::new(dir.path().join("state"));
        let proc = cais::HolderProcess::current().unwrap();
        let res = ledger
            .take(&cais::TakeRequest {
                pool: "acc1/pool".into(),
                units: 1.0,
                holder: "cai-run:a1".into(),
                capacity: 100.0,
                protected_reserve: 0.0,
                max_age_secs: 900,
                unmetered: true,
                process: proc,
                offer_key: "acc1/m-fast/a1".into(),
                lanes: 1,
                order_id: "o-busy".into(),
                attempt: 1,
                floors: Vec::new(),
            })
            .unwrap();
        assert!(matches!(res, cais::TakeOutcome::Granted(_)));

        // wait -> Decision::Wait (no reset cap)
        let mut o_wait = base_order("act");
        o_wait.tier = Some("fast".into());
        o_wait.order_type = OrderType::ThisTierWait;
        let p_wait = match_order(&cat, &o_wait, &[], &ledger, TEST_NOW).unwrap();
        assert!(
            matches!(
                p_wait.decision,
                Decision::Wait {
                    earliest_reset_at: None,
                    ..
                }
            ),
            "wait order must wait on busy lane: {:?}",
            p_wait.decision
        );

        // now -> skips busy offer and takes next available tier
        let mut o_now = base_order("act");
        o_now.tier = Some("fast".into());
        o_now.order_type = OrderType::NowAnyTier;
        let p_now = match_order(&cat, &o_now, &[], &ledger, TEST_NOW).unwrap();
        assert!(
            matches!(
                p_now.decision,
                Decision::Upgrade {
                    ref to_tier,
                    ref model,
                    ..
                } if to_tier == "standard" && model == "m-std"
            ),
            "now order must skip busy offer: {:?}",
            p_now.decision
        );

        // upgrade -> steps up at once to standard
        let mut o_upg = base_order("act");
        o_upg.tier = Some("fast".into());
        o_upg.order_type = OrderType::DeadlineThenUpgrade;
        let p_upg = match_order(&cat, &o_upg, &[], &ledger, TEST_NOW).unwrap();
        assert!(
            matches!(
                p_upg.decision,
                Decision::Upgrade {
                    ref to_tier,
                    ref model,
                    ..
                } if to_tier == "standard" && model == "m-std"
            ),
            "upgrade order must step up at once when tier is busy: {:?}",
            p_upg.decision
        );
    }
}
