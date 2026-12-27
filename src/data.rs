//! Loaders and cross-validation for `v/` (vendors), `a/` (accounts), and `p/` (profiles), plus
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

use crate::kinds::{KindEntry, load_kinds_vocab};

// The vendor files have one owner, caiv: its types and its loader.
pub use caiv::{
    Access, AccessPath, BriefVia, Model, OfferFloor, Vendor, expand_argv_model_and_file,
    validate_argv_template,
};

/// Commercial form of an account (data field on `a/`, never a separate letter).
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

fn default_unmeasured() -> String {
    "unmeasured".into()
}

fn default_declared_unmeasured() -> String {
    "declared, unmeasured".into()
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

/// One quota pool declared on an account (`a/<account>.toml`).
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

/// Account and entitlement declaration (`a/<account>.toml`).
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

/// Global declared account order (`p/order.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileOrder {
    #[serde(default = "default_declared_unmeasured")]
    pub status: String,
    pub account_order: Vec<String>,
}

/// Proven/declared settings for one `(kind, tier)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierSettings {
    #[serde(default)]
    pub tools: Option<bool>,
    #[serde(default)]
    pub min_context_tokens: Option<u64>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default = "default_unmeasured")]
    pub status: String,
}

/// One candidate entry within a tier's declared order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCandidate {
    pub account: String,
    pub model: String,
    #[serde(default)]
    pub access: Option<String>,
    #[serde(default = "default_unmeasured")]
    pub status: String,
}

/// One tier on a kind's ladder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierProfile {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_unmeasured")]
    pub status: String,
    pub settings: TierSettings,
    #[serde(default)]
    pub candidates: Vec<ProfileCandidate>,
}

/// Kind profile (`p/kinds/<kind>.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindProfile {
    pub kind: String,
    #[serde(default)]
    pub description: String,
    pub default_tier: String,
    #[serde(default)]
    pub tiers: Vec<TierProfile>,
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

/// Loaded and cross-validated `v/`, `a/`, and `p/` catalog.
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
    /// Load and cross-validate `v_dir`, `a_dir`, and `p_dir`.
    pub fn load(v_dir: &Path, a_dir: &Path, p_dir: &Path) -> Result<Self> {
        let vendors = load_vendors(v_dir)?;
        let accounts = load_accounts(a_dir)?;
        let order: ProfileOrder = read_file(&p_dir.join("order.toml"))?;
        let kinds = load_kinds(&p_dir.join("kinds"))?;
        let kinds_vocab_path = p_dir.join("kinds.toml");
        let kinds_vocab = if kinds_vocab_path.exists() {
            load_kinds_vocab(&kinds_vocab_path)?
        } else {
            Vec::new()
        };
        let catalog = Self {
            vendors,
            accounts,
            order,
            kinds,
            kinds_vocab,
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
            if kind != "*"
                && !vocab_ids.is_empty()
                && !vocab_ids.contains(kind)
                && !self.kinds.contains_key(kind)
            {
                bail!("{ctx}: floor kind {kind:?} not declared in p/kinds.toml or p/kinds/");
            }
            Ok(())
        };

        // 1. Validate vendors (unique access ids, unique model ids, no {brief} in argv, floors).
        for vendor in self.vendors.values() {
            let mut access_ids = HashSet::new();
            for acc in &vendor.access {
                if !access_ids.insert(acc.id.as_str()) {
                    bail!("vendor {}: duplicate access id {:?}", vendor.name, acc.id);
                }
                for f in &acc.floors {
                    validate_floor(
                        &f.kind,
                        f.min_percent,
                        &format!("vendor {} access {}", vendor.name, acc.id),
                    )?;
                }
            }
            let mut model_ids = HashSet::new();
            for m in &vendor.models {
                if !model_ids.insert(m.id.as_str()) {
                    bail!("vendor {}: duplicate model id {:?}", vendor.name, m.id);
                }
                for aid in &m.access {
                    if !access_ids.contains(aid.as_str()) {
                        bail!(
                            "vendor {}: model {} references unknown access {:?}",
                            vendor.name,
                            m.id,
                            aid
                        );
                    }
                }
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

        // 3. Validate p/order.toml (no duplicates, all accounts exist).
        let mut rank: HashMap<&str, usize> = HashMap::new();
        for (i, acc) in self.order.account_order.iter().enumerate() {
            if !self.accounts.contains_key(acc) {
                bail!("p/order.toml: unknown account {acc:?}");
            }
            if rank.insert(acc.as_str(), i).is_some() {
                bail!("p/order.toml: duplicate account {acc:?}");
            }
        }

        // 4. Validate p/kinds/*.toml (and cross-check against p/kinds.toml when present).
        for kp in self.kinds.values() {
            if !vocab_ids.is_empty() && !vocab_ids.contains(kp.kind.as_str()) {
                bail!(
                    "p/kinds/{}.toml: kind {:?} is not declared in p/kinds.toml",
                    kp.kind,
                    kp.kind
                );
            }
            if kp.tiers.is_empty() {
                bail!("p/kinds/{}.toml: no tiers declared", kp.kind);
            }
            let mut tier_ids = HashSet::new();
            for tier in &kp.tiers {
                if !tier_ids.insert(tier.id.as_str()) {
                    bail!("p/kinds/{}.toml: duplicate tier {:?}", kp.kind, tier.id);
                }
                let mut prev_rank = 0usize;
                for (idx, c) in tier.candidates.iter().enumerate() {
                    let Some(account) = self.accounts.get(&c.account) else {
                        bail!(
                            "p/kinds/{}.toml tier {} candidate {idx}: unknown account {:?}",
                            kp.kind,
                            tier.id,
                            c.account
                        );
                    };
                    let vendor = &self.vendors[&account.vendor];
                    let Some(model) = vendor.models.iter().find(|m| m.id == c.model) else {
                        bail!(
                            "p/kinds/{}.toml tier {} candidate {idx}: unknown model {:?} on account {:?}",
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
                            "p/kinds/{}.toml tier {} candidate {idx}: model {} does not support access {:?}",
                            kp.kind,
                            tier.id,
                            model.id,
                            aid
                        );
                    }
                    let Some(&r) = rank.get(c.account.as_str()) else {
                        bail!(
                            "p/kinds/{}.toml tier {} candidate {idx}: account {:?} not in p/order.toml",
                            kp.kind,
                            tier.id,
                            c.account
                        );
                    };
                    if r < prev_rank {
                        bail!(
                            "p/kinds/{}.toml tier {} candidate {idx} ({}/{}): violates account_order",
                            kp.kind,
                            tier.id,
                            c.account,
                            c.model
                        );
                    }
                    prev_rank = r;
                }
            }
            if !tier_ids.contains(kp.default_tier.as_str()) {
                bail!(
                    "p/kinds/{}.toml: default_tier {:?} not found in tiers",
                    kp.kind,
                    kp.default_tier
                );
            }
        }
        Ok(())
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
                            && let Some(offer) = self.derive_candidate_offer(kp, tp, c)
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
            bail!("unknown kind {kind_name:?}");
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
                    && let Some(offer) = self.derive_candidate_offer(kp, tp, c)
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
            // Prefer first enabled access on the account, else first declared access on model.
            model
                .access
                .iter()
                .find(|aid| acc.enabled_access.contains(aid))
                .or_else(|| model.access.first())
                .and_then(|aid| vendor.access.iter().find(|a| &a.id == aid))?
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

/// The launch for `model` of the card that `access` names, where the access declares no command
/// of its own: the card's launch whose command names the model after the card's model flag.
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
    card.launches.iter().find(|launch| {
        launch
            .argv
            .windows(2)
            .any(|pair| pair[0] == card.model_flag && pair[1] == model)
    })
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
            launch.argv.clone(),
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
pub(crate) fn read_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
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

fn load_kinds(dir: &Path) -> Result<BTreeMap<String, KindProfile>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let kp: KindProfile = read_file(&path)?;
        // `read_dir` has no order: of two profiles, which one counted would be chance.
        if let Some(other) = out.insert(kp.kind.clone(), kp) {
            bail!(
                "kind {:?} has two profiles in {}",
                other.kind,
                dir.display()
            );
        }
    }
    Ok(out)
}
