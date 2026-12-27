//! Review pairing: which maker may review which build, and what counts as a pass.
//!
//! The invariant: **the reviewer must be another maker than the builder**, and for a
//! Muse-built chain a Muse reviewer is never its own reviewer ("Muse never reads what
//! Muse built"). This module lifts that rule out of the engine script `rev1.sh` (the
//! specification) as a pure decision: classify a maker name into a family, pick the
//! first tier candidate whose family differs from every builder family, or refuse.
//!
//! Process and transport stay in the engine script, not here: ssh, `agy`, `claude-go`,
//! timeouts, and writing the verdict file are all I/O. `caim` only decides.

use serde::{Deserialize, Serialize};

/// Maker family of a model or reviewer name, classified by prefix/substring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MakerFamily {
    Muse,
    Google,
    Neon,
    Free,
    Other,
}

impl MakerFamily {
    /// Classify a maker name. Total: unknown names map to `Other`, never panic.
    ///
    /// The model maker decides, not the serving account: a `claude-*` name is Muse even
    /// when it is served through the Google plan, because the reviewer's blind spots
    /// follow the model that made the work.
    pub fn of(name: &str) -> Self {
        let n = name.trim().to_ascii_lowercase();
        if n.starts_with("muse-")
            || n.contains("claude")
            || matches!(
                n.as_str(),
                "muse" | "anthropic" | "haiku" | "sonnet" | "opus"
            )
        {
            MakerFamily::Muse
        } else if n.starts_with("neon") {
            // Checked before `google`: the Neon pilot is served on the Google plan, so
            // its names carry both words and the maker is Neon.
            MakerFamily::Neon
        } else if n.contains("google")
            || matches!(n.as_str(), "agy" | "gemini")
            || n.starts_with("gemini-")
        {
            MakerFamily::Google
        } else if is_free_pool_name(&n) {
            MakerFamily::Free
        } else if n == "go" {
            // The script's Muse builder marker (`BUILDERS` case `" go "`).
            MakerFamily::Muse
        } else {
            MakerFamily::Other
        }
    }
}

/// Known free-pool maker names.
fn is_free_pool_name(name: &str) -> bool {
    matches!(name, "auto" | "free-router" | "kilo-auto" | "hyd")
        || name.starts_with("nemotron-")
        || name.starts_with("north-mini-")
        || name.starts_with("savant")
        || name.starts_with("fla-")
}

/// Review effort tier, mirroring `rev1.sh`'s `routine|critical|neon` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewTier {
    Routine,
    Critical,
    Neon,
}

impl std::fmt::Display for ReviewTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewTier::Routine => f.write_str("routine"),
            ReviewTier::Critical => f.write_str("critical"),
            ReviewTier::Neon => f.write_str("neon"),
        }
    }
}

impl ReviewTier {
    /// The tier's reviewer candidates, in fallback order.
    pub fn candidates(self) -> &'static [&'static str] {
        match self {
            ReviewTier::Routine => &[
                "notebook-sonnet (claude)",
                "claude-sonnet-5-5-medium-google-plan",
            ],
            ReviewTier::Critical => &["claude-opus-5-5-high-google-plan"],
            ReviewTier::Neon => &["neon-google-plan"],
        }
    }
}

/// A request: the primary builder, every maker that touched the chain, and the tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequest {
    pub builder: String,
    pub builders: Vec<String>,
    pub tier: ReviewTier,
}

/// The outcome: a reviewer assignment, or a refusal with its reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "plan", rename_all = "kebab-case")]
pub enum ReviewPlan {
    Assign { reviewer: String, tier: ReviewTier },
    Refused { reason: String },
}

const INVARIANT: &str = "reviewer must be another maker than the builder";

/// Families a reviewer name belongs to. The Neon pilot runs on the Google plan, so a
/// `neon*` reviewer counts as both Neon and Google and is never paired with either.
fn reviewer_families(name: &str) -> Vec<MakerFamily> {
    let family = MakerFamily::of(name);
    if family == MakerFamily::Neon {
        vec![MakerFamily::Neon, MakerFamily::Google]
    } else {
        vec![family]
    }
}

/// Choose a reviewer for `req`, or refuse when no candidate is from another maker family.
pub fn plan_review(req: &ReviewRequest) -> ReviewPlan {
    let mut excluded: Vec<MakerFamily> = vec![MakerFamily::of(&req.builder)];
    for b in &req.builders {
        let fam = MakerFamily::of(b);
        if !excluded.contains(&fam) {
            excluded.push(fam);
        }
    }
    for cand in req.tier.candidates() {
        if reviewer_families(cand)
            .iter()
            .all(|fam| !excluded.contains(fam))
        {
            return ReviewPlan::Assign {
                reviewer: (*cand).to_owned(),
                tier: req.tier,
            };
        }
    }
    let reason = format!(
        "{INVARIANT}: no {:?} candidate is outside the builder families {excluded:?}",
        req.tier
    );
    ReviewPlan::Refused { reason }
}

/// True only for exactly `LAND` (trimmed, case-sensitive). Anything else fails closed.
pub fn is_land_verdict(first_line: &str) -> bool {
    first_line.trim() == "LAND"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(builder: &str, builders: &[&str], tier: ReviewTier) -> ReviewRequest {
        ReviewRequest {
            builder: builder.to_owned(),
            builders: builders.iter().map(|b| (*b).to_owned()).collect(),
            tier,
        }
    }

    fn assigned(plan: &ReviewPlan) -> Option<(&str, ReviewTier)> {
        match plan {
            ReviewPlan::Assign { reviewer, tier } => Some((reviewer.as_str(), *tier)),
            ReviewPlan::Refused { .. } => None,
        }
    }

    #[test]
    fn muse_builder_refused_on_routine_and_critical() {
        for builder in ["go", "muse-go", "claude-opus-5-5-high", "muse-ember-1.1"] {
            for tier in [ReviewTier::Routine, ReviewTier::Critical] {
                let plan = plan_review(&req(builder, &[builder], tier));
                assert!(
                    matches!(plan, ReviewPlan::Refused { .. }),
                    "{builder} / {tier:?} must refuse, got {plan:?}"
                );
            }
        }
    }

    #[test]
    fn short_and_vendor_names_are_no_way_to_review_oneself() {
        for builder in ["muse", "anthropic", "haiku", "Sonnet", "opus"] {
            assert_eq!(MakerFamily::of(builder), MakerFamily::Muse, "{builder}");
        }
        assert_eq!(MakerFamily::of("gemini"), MakerFamily::Google);
    }

    #[test]
    fn muse_builder_assignable_on_neon() {
        for builder in ["go", "muse-go"] {
            let plan = plan_review(&req(builder, &[builder], ReviewTier::Neon));
            assert_eq!(
                assigned(&plan),
                Some(("neon-google-plan", ReviewTier::Neon))
            );
        }
    }

    #[test]
    fn google_builder_refused_for_neon_but_routine_assigns() {
        for builder in ["agy", "gemini-4-neon-high"] {
            let neon = plan_review(&req(builder, &[builder], ReviewTier::Neon));
            assert!(
                matches!(neon, ReviewPlan::Refused { .. }),
                "{builder} / neon must refuse, got {neon:?}"
            );
            let routine = plan_review(&req(builder, &[builder], ReviewTier::Routine));
            assert_eq!(
                assigned(&routine),
                Some(("notebook-sonnet (claude)", ReviewTier::Routine))
            );
        }
    }

    #[test]
    fn free_builder_assignable_on_all_tiers() {
        for builder in [
            "fla-auto",
            "nemotron-3-super-120b",
            "savant",
            "savant-1.4-free",
        ] {
            for tier in [ReviewTier::Routine, ReviewTier::Critical, ReviewTier::Neon] {
                let plan = plan_review(&req(builder, &[builder], tier));
                assert!(
                    assigned(&plan).is_some(),
                    "{builder} / {tier:?} must assign, got {plan:?}"
                );
            }
        }
    }

    #[test]
    fn unknown_builder_is_other_and_gets_first_candidate() {
        assert_eq!(MakerFamily::of("totally-unknown-maker"), MakerFamily::Other);
        assert_eq!(MakerFamily::of(""), MakerFamily::Other);
        let plan = plan_review(&req("totally-unknown-maker", &[], ReviewTier::Routine));
        assert_eq!(
            assigned(&plan),
            Some(("notebook-sonnet (claude)", ReviewTier::Routine))
        );
    }

    #[test]
    fn neon_names_classify_as_neon_not_google() {
        for name in ["neon", "neon-high", "neon-google-plan"] {
            assert_eq!(MakerFamily::of(name), MakerFamily::Neon, "{name}");
        }
        // The Neon pilot is Google-served, so a Neon reviewer is excluded for a Neon
        // builder, a Google builder, and vice versa.
        for builder in ["neon", "neon-high", "agy", "gemini-4-neon-high"] {
            let plan = plan_review(&req(builder, &[], ReviewTier::Neon));
            assert!(
                matches!(plan, ReviewPlan::Refused { .. }),
                "{builder} / neon must refuse, got {plan:?}"
            );
        }
        // A Muse builder may still take the Neon reviewer.
        let plan = plan_review(&req("go", &[], ReviewTier::Neon));
        assert_eq!(
            assigned(&plan),
            Some(("neon-google-plan", ReviewTier::Neon))
        );
    }

    #[test]
    fn neon_builder_in_builders_list_blocks_neon_reviewer() {
        let plan = plan_review(&req("go", &["go", "neon-high"], ReviewTier::Neon));
        assert!(
            matches!(plan, ReviewPlan::Refused { .. }),
            "a Neon co-builder must block the Neon reviewer, got {plan:?}"
        );
    }

    #[test]
    fn any_builder_family_in_builders_blocks_that_family() {
        // A Muse primary builder with a Google co-builder: Neon is also blocked.
        let plan = plan_review(&req("go", &["go", "agy"], ReviewTier::Neon));
        assert!(matches!(plan, ReviewPlan::Refused { .. }), "{plan:?}");
    }

    #[test]
    fn muse_never_reviews_muse_everywhere() {
        let builders = [
            "go",
            "muse-go",
            "claude-sonnet-5-5-low",
            "agy",
            "gemini-4-neon-high",
            "neon-google-plan",
            "fla-auto",
            "nemotron-3-super-120b",
            "mystery-maker",
        ];
        let tiers = [ReviewTier::Routine, ReviewTier::Critical, ReviewTier::Neon];
        for builder in builders {
            for tier in tiers {
                let plan = plan_review(&req(builder, &[builder], tier));
                if let Some((reviewer, _)) = assigned(&plan) {
                    let bf = MakerFamily::of(builder);
                    let rf = MakerFamily::of(reviewer);
                    assert!(
                        bf != rf,
                        "{builder} ({bf:?}) assigned same-family reviewer {reviewer}"
                    );
                    assert!(
                        !(bf == MakerFamily::Muse && rf == MakerFamily::Muse),
                        "{builder} Muse builder got Muse reviewer {reviewer}"
                    );
                }
            }
        }
    }

    #[test]
    fn land_verdict_is_exact_and_fail_closed() {
        assert!(is_land_verdict("LAND"));
        assert!(is_land_verdict("  LAND\n"));
        assert!(!is_land_verdict("FIX"));
        assert!(!is_land_verdict(""));
        assert!(!is_land_verdict("land"));
        assert!(!is_land_verdict("LANDING"));
        assert!(!is_land_verdict("LAND because everything passed"));
    }

    #[test]
    fn tier_serde_is_kebab_case() {
        assert_eq!(
            serde_json::to_string(&ReviewTier::Neon).unwrap(),
            "\"neon\""
        );
        assert_eq!(
            serde_json::to_string(&ReviewTier::Routine).unwrap(),
            "\"routine\""
        );
        let plan = plan_review(&req("go", &["go"], ReviewTier::Routine));
        let val = serde_json::to_value(&plan).unwrap();
        assert_eq!(val["plan"], "refused");
    }
}
