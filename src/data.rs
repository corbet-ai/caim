//! Loaders and cross-validation for vendors, accounts and profiles, plus
//! dynamic derivation of executable offers. The files belong to other repositories: they are
//! read with `caiv`'s reader, which passes over an added field and refuses one about zones,
//! prices or rights.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use caih::{BriefViaCard, CardLaunch, HarnessCard};
use caio::{ObserverConfig, PoolTarget};
use caiv::{load_vendors, read};
use serde::{Deserialize, Serialize};

use crate::kinds::KindEntry;

// The vendor files have one owner, caiv: its types and its loader.
pub use caiv::{
    Access, AccessPath, BriefVia, InputKind, Model, OfferFloor, Vendor, expand_argv_model_and_file,
    validate_argv_template,
};

// The profile files have one owner, caip: its types and its loader.
pub use caip::{KindProfile, ProfileCandidate, ProfileOrder, TierProfile, TierSettings};

/// Commercial form of an account (a field of its file, never a separate letter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BillingForm {
    Free,
    Subscription,
    Metered,
    Credits,
}

impl BillingForm {
    pub fn as_str(self) -> &'static str {
        match self {
            BillingForm::Free => "free",
            BillingForm::Subscription => "subscription",
            BillingForm::Metered => "metered",
            BillingForm::Credits => "credits",
        }
    }
}

impl fmt::Display for BillingForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Data confidentiality zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Zone {
    Public,
    Private,
    Confidential,
}

impl Zone {
    pub fn as_str(self) -> &'static str {
        match self {
            Zone::Public => "public",
            Zone::Private => "private",
            Zone::Confidential => "confidential",
        }
    }
}

impl fmt::Display for Zone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn default_capacity() -> f64 {
    100.0
}

fn default_unit() -> String {
    "percent".into()
}

fn default_max_age_secs() -> u64 {
    caio::DEFAULT_MAX_AGE_SECS
}

/// Seconds of a launch that neither the access nor a card limits.
const DEFAULT_TIMEOUT_SECS: u64 = 1800;

fn default_retry_after_secs() -> u64 {
    300
}

/// Account-level floor optionally scoped to specific model ids.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountFloor {
    pub kind: String,
    pub meter: caio::MeterKind,
    pub min_percent: f64,
    #[serde(default)]
    pub models: Vec<String>,
}

/// One quota pool declared on an account (`accounts/<account>.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolDecl {
    pub id: String,
    #[serde(default)]
    pub quota_groups: Vec<String>,
    #[serde(default = "default_unit")]
    pub unit: String,
    #[serde(default = "default_capacity")]
    pub capacity: f64,
    #[serde(default)]
    pub protected_reserve: f64,
    #[serde(default = "default_max_age_secs")]
    pub max_age_secs: u64,
    #[serde(default)]
    pub unmetered: bool,
    /// Declared parallel lanes for offers on this pool (0 = unlimited).
    #[serde(default)]
    pub lanes: u32,
    #[serde(default)]
    pub shared_with: Vec<String>,
    #[serde(default)]
    pub observer: Option<ObserverConfig>,
    /// Declared cooldown in seconds when a quota refusal reports no reset time.
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    /// Day the facts here were read, `YYYY-MM-DD`; kept for the owner of the format, unused here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    /// Where they were read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// An account that is switched off: never offered by itself, not even as the only one; a job
/// may still name it ([`crate::match_target_offer`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Off {
    /// Day it was switched off, `YYYY-MM-DD`.
    pub since: String,
    /// Why.
    pub reason: String,
}

/// Account and entitlement declaration (`accounts/<account>.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    #[serde(skip)]
    pub name: String,
    pub title: String,
    pub vendor: String,
    pub form: BillingForm,
    #[serde(default)]
    pub zones: Vec<Zone>,
    #[serde(default)]
    pub enabled_access: Vec<String>,
    #[serde(default)]
    pub models_allow: Vec<String>,
    #[serde(default)]
    pub notes: String,
    /// Review-only account (Astra): never for builds, only reviewer orders. Pure data.
    #[serde(default)]
    pub review_only: bool,
    /// Present: the account is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off: Option<Off>,
    #[serde(default)]
    pub pools: Vec<PoolDecl>,
    /// Declared cooldown in seconds when a quota refusal reports no reset time.
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    /// Meter floors required before this account serves matching order kinds.
    #[serde(default)]
    pub floors: Vec<AccountFloor>,
    /// Day the facts here were read, `YYYY-MM-DD`; kept for the owner of the format, unused here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    /// Where they were read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Derived executable offer (computed at runtime, never stored).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub model: String,
    pub label: String,
    pub vendor: String,
    pub account: String,
    pub access_id: String,
    pub access_path: AccessPath,
    pub maker: String,
    /// The model's name in the public lists, by which its price is found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_as: Option<String>,
    pub possible_makers: Vec<String>,
    pub routed_maker: bool,
    pub form: BillingForm,
    pub price_label: String,
    pub price_input_per_mtok: Option<f64>,
    pub price_output_per_mtok: Option<f64>,
    pub zones: Vec<Zone>,
    pub quota_pools: Vec<String>,
    pub tools: bool,
    pub context_tokens: Option<u64>,
    /// What the model reads besides text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<InputKind>,
    pub runnable: bool,
    pub output: String,
    pub timeout_secs: u64,
    pub brief_via: BriefVia,
    pub argv: Vec<String>,
    #[serde(default)]
    pub harness: String,
    /// Parallel lanes declared for THIS offer (access, then model, then account pool).
    #[serde(default)]
    pub lanes: u32,
    /// Review-only offer (declared on access or account): never for builds.
    #[serde(default)]
    pub review_only: bool,
    /// Cooldown seconds applied when a quota refusal gives no reset time.
    #[serde(default = "default_retry_after_secs")]
    pub retry_after_secs: u64,
    /// Meter floors declared on this offer (access, model, and matching account floors).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub floors: Vec<OfferFloor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Vendors, accounts and profiles, loaded and checked against each other.
#[derive(Debug, Clone)]
pub struct Catalog {
    pub vendors: BTreeMap<String, Vendor>,
    pub accounts: BTreeMap<String, Account>,
    pub order: ProfileOrder,
    pub kinds: BTreeMap<String, KindProfile>,
    pub kinds_vocab: Vec<KindEntry>,
    /// The harness cards, for the accesses that leave their launch to a card.
    cards: Vec<HarnessCard>,
}

impl Catalog {
    /// The same catalogue for a caller who starts from these harness `cards` and not from the
    /// ones built into `caih`: an offer is runnable when its card has a launch for it.
    #[must_use]
    pub fn with_cards(mut self, cards: Vec<HarnessCard>) -> Self {
        self.cards = cards;
        self
    }

    /// Load and cross-validate `v_dir`, `a_dir`, and `p_dir`.
    pub fn load(v_dir: &Path, a_dir: &Path, p_dir: &Path) -> Result<Self> {
        Self::declared(Some(v_dir), Some(a_dir), Some(p_dir))
    }

    /// The catalogue of the folders that are named. Without one of its own it holds what is the
    /// same for everybody, the built-in vendors and kinds of work, and no account and no
    /// candidate: whose those are nobody can know but the one who has them.
    pub fn declared(
        vendors: Option<&Path>,
        accounts: Option<&Path>,
        profiles: Option<&Path>,
    ) -> Result<Self> {
        let vendors = vendors.map_or_else(caiv::built_in_vendors, load_vendors)?;
        let accounts = accounts.map_or_else(|| Ok(BTreeMap::new()), load_accounts)?;
        let profiles = profiles.map_or_else(caip::Profiles::undeclared, caip::load_profiles)?;
        let catalog = Self {
            vendors,
            accounts,
            order: profiles.order,
            kinds: profiles.kinds,
            kinds_vocab: profiles.kinds_vocab,
            cards: caih::embedded_cards()?,
        };
        catalog.validate()?;
        Ok(catalog)
    }

    fn validate(&self) -> Result<()> {
        let vocab_ids: HashSet<&str> = self.kinds_vocab.iter().map(|k| k.id.as_str()).collect();
        let validate_floor = |kind: &str, min_percent: f64, ctx: &str| -> Result<()> {
            if kind.trim().is_empty() {
                bail!("{ctx}: floor kind must not be empty");
            }
            if !min_percent.is_finite() || !(0.0..=100.0).contains(&min_percent) {
                bail!("{ctx}: floor min_percent {min_percent} must be finite in 0..=100");
            }
            if kind != "*" && !vocab_ids.contains(kind) && !self.kinds.contains_key(kind) {
                bail!("{ctx}: floor kind {kind:?} is not among the kinds of work");
            }
            Ok(())
        };

        // 1. Validate vendor floors against known kinds (caiv::load_vendors checks access/model uniqueness and references).
        for vendor in self.vendors.values() {
            for acc in &vendor.access {
                for f in &acc.floors {
                    validate_floor(
                        &f.kind,
                        f.min_percent,
                        &format!("vendor {} access {}", vendor.name, acc.id),
                    )?;
                }
            }
            for m in &vendor.models {
                for f in &m.floors {
                    validate_floor(
                        &f.kind,
                        f.min_percent,
                        &format!("vendor {} model {}", vendor.name, m.id),
                    )?;
                }
            }
        }

        // 2. Validate accounts (vendor exists, access exists, globally unique pool ids).
        let mut pool_ids = HashSet::new();
        for account in self.accounts.values() {
            let Some(vendor) = self.vendors.get(&account.vendor) else {
                bail!(
                    "account {}: unknown vendor {:?}",
                    account.name,
                    account.vendor
                );
            };
            let v_access: HashSet<&str> = vendor.access.iter().map(|a| a.id.as_str()).collect();
            for aid in &account.enabled_access {
                if !v_access.contains(aid.as_str()) {
                    bail!(
                        "account {}: enabled_access {:?} not declared on vendor {}",
                        account.name,
                        aid,
                        vendor.name
                    );
                }
            }
            let v_models: HashSet<&str> = vendor.models.iter().map(|m| m.id.as_str()).collect();
            for mid in &account.models_allow {
                if !v_models.contains(mid.as_str()) {
                    bail!(
                        "account {}: models_allow {:?} not declared on vendor {}",
                        account.name,
                        mid,
                        vendor.name
                    );
                }
            }
            for f in &account.floors {
                validate_floor(&f.kind, f.min_percent, &format!("account {}", account.name))?;
            }
            for pool in &account.pools {
                if !pool_ids.insert(pool.id.as_str()) {
                    bail!("duplicate pool id {:?} across accounts", pool.id);
                }
                if pool.protected_reserve < 0.0 || !pool.protected_reserve.is_finite() {
                    bail!(
                        "account {}: pool {} has invalid protected_reserve",
                        account.name,
                        pool.id
                    );
                }
                if pool.capacity < 0.0 || !pool.capacity.is_finite() {
                    bail!(
                        "account {}: pool {} has invalid capacity",
                        account.name,
                        pool.id
                    );
                }
                if pool.max_age_secs == 0 {
                    bail!(
                        "account {}: pool {} has max_age_secs = 0 (must be > 0)",
                        account.name,
                        pool.id
                    );
                }
                let mut seen_shared = HashSet::new();
                for other in &pool.shared_with {
                    if !self.accounts.contains_key(other) {
                        bail!(
                            "account {}: pool {} shared_with unknown account {:?}",
                            account.name,
                            pool.id,
                            other
                        );
                    }
                    if other == &account.name {
                        bail!(
                            "account {}: pool {} shared_with must not list owning account",
                            account.name,
                            pool.id
                        );
                    }
                    if !seen_shared.insert(other.as_str()) {
                        bail!(
                            "account {}: pool {} has duplicate shared_with {:?}",
                            account.name,
                            pool.id,
                            other
                        );
                    }
                }
                if let Some(obs) = &pool.observer
                    && !obs.argv.is_empty()
                {
                    validate_argv_template(
                        &obs.argv,
                        BriefVia::Stdin,
                        &format!("account {} pool {} observer", account.name, pool.id),
                    )?;
                }
            }
        }

        // 3. Cross-check order.toml: its accounts exist (caip validated self-contained rules).
        let mut rank: HashMap<&str, usize> = HashMap::new();
        for (i, acc) in self.order.account_order.iter().enumerate() {
            if !self.accounts.contains_key(acc) {
                bail!("order.toml: unknown account {acc:?}");
            }
            rank.insert(acc.as_str(), i);
        }

        // 4. Cross-check the candidates of kinds/*.toml against accounts, vendors, and account_order.
        for kp in self.kinds.values() {
            for tier in &kp.tiers {
                let mut prev_rank = 0usize;
                for (idx, c) in tier.candidates.iter().enumerate() {
                    let Some(account) = self.accounts.get(&c.account) else {
                        bail!(
                            "kinds/{}.toml tier {} candidate {idx}: unknown account {:?}",
                            kp.kind,
                            tier.id,
                            c.account
                        );
                    };
                    let vendor = &self.vendors[&account.vendor];
                    let Some(model) = vendor.models.iter().find(|m| m.id == c.model) else {
                        bail!(
                            "kinds/{}.toml tier {} candidate {idx}: unknown model {:?} on account {:?}",
                            kp.kind,
                            tier.id,
                            c.model,
                            c.account
                        );
                    };
                    if let Some(aid) = &c.access
                        && !model.access.iter().any(|a| a == aid)
                    {
                        bail!(
                            "kinds/{}.toml tier {} candidate {idx}: model {} does not support access {:?}",
                            kp.kind,
                            tier.id,
                            model.id,
                            aid
                        );
                    }
                    let Some(&r) = rank.get(c.account.as_str()) else {
                        bail!(
                            "kinds/{}.toml tier {} candidate {idx}: account {:?} not in order.toml",
                            kp.kind,
                            tier.id,
                            c.account
                        );
                    };
                    if r < prev_rank {
                        bail!(
                            "kinds/{}.toml tier {} candidate {idx} ({}/{}): violates account_order",
                            kp.kind,
                            tier.id,
                            c.account,
                            c.model
                        );
                    }
                    prev_rank = r;
                }
            }
        }
        Ok(())
    }

    /// Why no order of this kind can be served: nobody knows the word, or nobody is declared for
    /// the work.
    pub fn unserved(&self, kind: &str) -> String {
        let what = if self.kinds_vocab.iter().any(|k| k.id == kind) {
            "nothing is offered yet for kind"
        } else {
            "unknown kind"
        };
        let served: Vec<&str> = self.kinds.keys().map(String::as_str).collect();
        if served.is_empty() {
            return format!("{what} {kind:?}; no profile says who does which kind of work");
        }
        let served = served.join(", ");
        format!("{what} {kind:?}; there are offers for {served}")
    }

    /// Build `PoolTarget`s for `caio::observe_all` in declared `account_order`.
    pub fn pool_targets(&self) -> Vec<PoolTarget> {
        let mut out = Vec::new();
        for acc_name in self.ordered_account_names() {
            let acc = &self.accounts[acc_name];
            for p in &acc.pools {
                let observer = p.observer.clone().unwrap_or(ObserverConfig {
                    kind: caio::ObserverKind::None,
                    provider: None,
                    group: None,
                    argv: vec![],
                    timeout_secs: 25,
                });
                out.push(PoolTarget {
                    account: acc.name.clone(),
                    vendor: acc.vendor.clone(),
                    pool: p.id.clone(),
                    unit: p.unit.clone(),
                    capacity: p.capacity,
                    protected_reserve: p.protected_reserve,
                    max_age_secs: p.max_age_secs,
                    observer,
                });
            }
        }
        out
    }

    /// Look up a pool declaration by its globally unique pool id.
    pub fn pool_decl(&self, pool_id: &str) -> Option<(&Account, &PoolDecl)> {
        for acc in self.accounts.values() {
            if let Some(p) = acc.pools.iter().find(|p| p.id == pool_id) {
                return Some((acc, p));
            }
        }
        None
    }

    /// Return all quota pools (owned by `acc` plus any pool on another account whose `shared_with`
    /// includes `acc.name`) that match `model.quota_group`.
    pub fn quota_pools_for(&self, acc: &Account, model: &Model) -> Vec<String> {
        let matches_group = |p: &PoolDecl| {
            p.quota_groups.is_empty()
                || model
                    .quota_group
                    .as_deref()
                    .is_some_and(|qg| p.quota_groups.iter().any(|pg| pg == qg))
        };
        let mut pools = Vec::new();
        for p in &acc.pools {
            if matches_group(p) {
                pools.push(p.id.clone());
            }
        }
        for other_name in self.ordered_account_names() {
            if other_name == acc.name {
                continue;
            }
            let other = &self.accounts[other_name];
            for p in &other.pools {
                if p.shared_with.iter().any(|s| s == &acc.name)
                    && matches_group(p)
                    && !pools.contains(&p.id)
                {
                    pools.push(p.id.clone());
                }
            }
        }
        pools
    }

    /// Derive every executable offer (`model x vendor x account x access x pools x price x zones`)
    /// in declared `account_order`, without those of accounts that are off. Never stored on
    /// disk.
    pub fn derive_offers(&self) -> Vec<Offer> {
        let mut out = self.named_offers();
        out.retain(|offer| self.off(&offer.account).is_none());
        out
    }

    /// Why `account` is off, if it is.
    pub(crate) fn off(&self, account: &str) -> Option<&Off> {
        self.accounts.get(account)?.off.as_ref()
    }

    /// Every offer a job can name, those of accounts that are off among them.
    pub(crate) fn named_offers(&self) -> Vec<Offer> {
        let mut out = Vec::new();
        for acc_name in self.ordered_account_names() {
            let acc = &self.accounts[acc_name];
            let vendor = &self.vendors[&acc.vendor];
            for model in &vendor.models {
                if !acc.models_allow.is_empty() && !acc.models_allow.iter().any(|m| m == &model.id)
                {
                    continue;
                }
                let quota_pools = self.quota_pools_for(acc, model);
                for aid in &model.access {
                    let Some(access) = vendor.access.iter().find(|a| &a.id == aid) else {
                        continue;
                    };
                    let enabled_on_account = acc.enabled_access.iter().any(|a| a == aid);
                    out.push(build_offer(
                        vendor,
                        acc,
                        model,
                        access,
                        card_launch(&self.cards, access, &model.id),
                        quota_pools.clone(),
                        enabled_on_account,
                        None,
                        None,
                        None,
                    ));
                }
            }
        }
        out
    }

    /// Derive offers for a profile filter (`--kind`, optional `--tier`), preserving declared
    /// tier ladder and candidate order. Passing `--tier` alone filters across all kinds' profiles
    /// (and errors if no kind declares that tier).
    pub fn offers_for_profile(&self, kind: Option<&str>, tier: Option<&str>) -> Result<Vec<Offer>> {
        let Some(kind_name) = kind else {
            let Some(want_tier) = tier else {
                return Ok(self.derive_offers());
            };
            let mut out = Vec::new();
            let mut matched_tier = false;
            for kp in self.kinds.values() {
                for tp in &kp.tiers {
                    if tp.id != want_tier {
                        continue;
                    }
                    matched_tier = true;
                    for c in &tp.candidates {
                        if self.off(&c.account).is_none()
                            && let Some(offer) =
                                self.derive_candidate_offer(kp, tp, c, tier_needs_tools(tp))
                        {
                            out.push(offer);
                        }
                    }
                }
            }
            if !matched_tier {
                bail!("no kind has tier {want_tier:?}");
            }
            return Ok(out);
        };
        let Some(kp) = self.kinds.get(kind_name) else {
            bail!("{}", self.unserved(kind_name));
        };
        let mut out = Vec::new();
        for tp in &kp.tiers {
            if let Some(want_tier) = tier
                && tp.id != want_tier
            {
                continue;
            }
            for c in &tp.candidates {
                if self.off(&c.account).is_none()
                    && let Some(offer) =
                        self.derive_candidate_offer(kp, tp, c, tier_needs_tools(tp))
                {
                    out.push(offer);
                }
            }
        }
        if let Some(want_tier) = tier
            && !kp.tiers.iter().any(|t| t.id == want_tier)
        {
            bail!("kind {kind_name:?} has no tier {want_tier:?}");
        }
        Ok(out)
    }

    pub(crate) fn is_model_disallowed(&self, account: &str, model: &str) -> bool {
        let Some(acc) = self.accounts.get(account) else {
            return false;
        };
        !acc.models_allow.is_empty() && !acc.models_allow.iter().any(|m| m == model)
    }

    pub(crate) fn derive_candidate_offer(
        &self,
        kp: &KindProfile,
        tp: &TierProfile,
        c: &ProfileCandidate,
        needs_tools: bool,
    ) -> Option<Offer> {
        let acc = self.accounts.get(&c.account)?;
        if !acc.models_allow.is_empty() && !acc.models_allow.iter().any(|m| m == &c.model) {
            return None;
        }
        let vendor = self.vendors.get(&acc.vendor)?;
        let model = vendor.models.iter().find(|m| m.id == c.model)?;
        let access = if let Some(aid) = &c.access {
            vendor.access.iter().find(|a| &a.id == aid)?
        } else {
            // The first enabled access of the model that will do. Where a model answers a plain
            // question by itself, the access without a harness stands first: an order that needs
            // tools passes it over. Where none will do, the first enabled one is taken, or else
            // the first declared one, and the matcher then says what is wrong with it.
            let ways = || {
                model
                    .access
                    .iter()
                    .filter_map(|aid| vendor.access.iter().find(|a| &a.id == aid))
            };
            let enabled = |a: &&Access| acc.enabled_access.contains(&a.id);
            ways()
                .filter(enabled)
                .find(|a| a.tools || !needs_tools)
                .or_else(|| ways().find(enabled))
                .or_else(|| ways().next())?
        };
        let enabled = acc.enabled_access.iter().any(|a| a == &access.id);
        let quota_pools = self.quota_pools_for(acc, model);
        Some(build_offer(
            vendor,
            acc,
            model,
            access,
            card_launch(&self.cards, access, &model.id),
            quota_pools,
            enabled,
            Some(kp.kind.clone()),
            Some(tp.id.clone()),
            Some(c.status.clone()),
        ))
    }

    fn ordered_account_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .order
            .account_order
            .iter()
            .map(String::as_str)
            .collect();
        for name in self.accounts.keys() {
            if !names.contains(&name.as_str()) {
                names.push(name.as_str());
            }
        }
        names
    }
}

/// Whether every order on this tier needs tools, whatever the order itself says.
pub(crate) fn tier_needs_tools(tier: &TierProfile) -> bool {
    tier.settings.tools == Some(true)
}

/// The launch of `card` that starts `model` through the access `access`, in this order:
/// 1. the launch named like the access, when its command names this model or takes any
///    (`{model}`);
/// 2. another launch whose command names exactly this model;
/// 3. the only launch of a card, when it takes any model.
///
/// Nothing else: a card with several launches has them for different providers or rights, and a
/// launch picked for want of a better one would run the order somewhere else than was matched.
pub fn launch_for<'c>(card: &'c HarnessCard, access: &str, model: &str) -> Option<&'c CardLaunch> {
    let takes_any = |l: &CardLaunch| l.argv.iter().any(|a| a.contains("{model}"));
    // The whole word, or what follows the provider in `provider/model`; no part of a longer name.
    let names_it = |l: &CardLaunch| {
        !takes_any(l)
            && l.argv
                .iter()
                .any(|a| a == model || a.rsplit_once('/').is_some_and(|(_, tail)| tail == model))
    };
    let named = || card.launches.iter().filter(|l| l.id == access);
    named()
        .find(|l| names_it(l))
        .or_else(|| named().find(|l| takes_any(l)))
        .or_else(|| card.launches.iter().find(|l| names_it(l)))
        .or_else(|| match card.launches.as_slice() {
            [only] if takes_any(only) => Some(only),
            _ => None,
        })
}

/// The launch the card of `access` holds for `model`, where the access declares no command.
fn card_launch<'c>(
    cards: &'c [HarnessCard],
    access: &Access,
    model: &str,
) -> Option<&'c CardLaunch> {
    // An endpoint is reached directly, never through a harness command.
    if !access.argv.is_empty() || !access.endpoint.is_empty() {
        return None;
    }
    let card = cards.iter().find(|card| card.harness == access.harness)?;
    launch_for(card, &access.id, model)
}

#[allow(clippy::too_many_arguments)]
fn build_offer(
    vendor: &Vendor,
    acc: &Account,
    model: &Model,
    access: &Access,
    launch: Option<&CardLaunch>,
    quota_pools: Vec<String>,
    enabled: bool,
    kind: Option<String>,
    tier: Option<String>,
    status: Option<String>,
) -> Offer {
    let price_label = match (
        acc.form,
        model.price_input_per_mtok,
        model.price_output_per_mtok,
    ) {
        (BillingForm::Free, _, _) => "free".into(),
        (BillingForm::Subscription, _, _) => "subscription".into(),
        (BillingForm::Credits, _, _) => "credits".into(),
        (BillingForm::Metered, Some(i), Some(o)) => format!("${i:.2}/${o:.2} per Mtok"),
        (BillingForm::Metered, _, _) => "metered".into(),
    };

    // The access' own command, or else the launch its harness card holds for this model.
    let (argv, output, timeout_secs, brief_via) = match launch {
        Some(launch) => (
            expand_argv_model_and_file(&launch.argv, &model.id, None).unwrap_or_default(),
            launch.output.clone(),
            launch.timeout_secs,
            match launch.brief_via {
                BriefViaCard::Stdin => BriefVia::Stdin,
                BriefViaCard::FileArg => BriefVia::FileArg,
            },
        ),
        None => (
            expand_argv_model_and_file(&access.argv, &model.id, None).unwrap_or_default(),
            access.output.clone(),
            access.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS),
            access.brief_via.unwrap_or_default(),
        ),
    };
    let runnable = enabled && !argv.is_empty();

    // Lanes belong to the offer: access declaration wins, then the model's, then the
    // account pool's (legacy). A balance still belongs to the pool.
    let pool_lanes = acc
        .pools
        .iter()
        .filter(|pool| {
            pool.quota_groups.is_empty()
                || model
                    .quota_group
                    .as_deref()
                    .is_some_and(|qg| pool.quota_groups.iter().any(|pg| pg == qg))
                || acc.pools.len() == 1
        })
        .map(|pool| pool.lanes)
        // 0 means no limit, so it must not win over a pool that has one.
        .filter(|&lanes| lanes > 0)
        .min()
        .unwrap_or(0);
    let lanes = if access.lanes > 0 {
        access.lanes
    } else if model.lanes > 0 {
        model.lanes
    } else {
        pool_lanes
    };
    let review_only = access.review_only || acc.review_only;
    let pool_retry = acc
        .pools
        .iter()
        .filter(|pool| {
            pool.quota_groups.is_empty()
                || model
                    .quota_group
                    .as_deref()
                    .is_some_and(|qg| pool.quota_groups.iter().any(|pg| pg == qg))
                || acc.pools.len() == 1
        })
        .find_map(|pool| pool.retry_after_secs);
    let retry_after_secs = access
        .retry_after_secs
        .or(model.retry_after_secs)
        .or(acc.retry_after_secs)
        .or(pool_retry)
        .unwrap_or_else(default_retry_after_secs);
    let mut floors: Vec<OfferFloor> = Vec::new();
    floors.extend(access.floors.iter().cloned());
    floors.extend(model.floors.iter().cloned());
    for af in &acc.floors {
        if af.models.is_empty() || af.models.iter().any(|m| m == &model.id) {
            floors.push(OfferFloor {
                kind: af.kind.clone(),
                meter: af.meter,
                min_percent: af.min_percent,
            });
        }
    }
    let harness = if access.harness.is_empty() {
        access.argv.first().cloned().unwrap_or_default()
    } else {
        access.harness.clone()
    };
    Offer {
        model: model.id.clone(),
        label: if model.label.is_empty() {
            model.id.clone()
        } else {
            model.label.clone()
        },
        vendor: vendor.name.clone(),
        account: acc.name.clone(),
        access_id: access.id.clone(),
        access_path: access.path,
        maker: model.maker.clone(),
        listed_as: model.listed_as.clone(),
        possible_makers: model.possible_makers.clone(),
        routed_maker: model.is_routed_maker(),
        form: acc.form,
        price_label,
        price_input_per_mtok: model.price_input_per_mtok,
        price_output_per_mtok: model.price_output_per_mtok,
        zones: acc.zones.clone(),
        quota_pools,
        tools: access.tools,
        context_tokens: model.context_tokens,
        inputs: model.inputs.clone(),
        runnable,
        output,
        timeout_secs,
        brief_via,
        argv,
        harness,
        lanes,
        review_only,
        retry_after_secs,
        floors,
        kind,
        tier,
        status,
    }
}

/// Read one data file of another repository: see [`caiv::read`].
fn read_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    read::parse(&text)
        .with_context(|| format!("parse {}", path.display()))?
        .accept(path, false)
        .map_err(anyhow::Error::msg)
}

fn load_accounts(dir: &Path) -> Result<BTreeMap<String, Account>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .context("account file stem")?
            .to_owned();
        let mut a: Account = read_file(&path)?;
        a.name = name.clone();
        out.insert(name, a);
    }
    Ok(out)
}
