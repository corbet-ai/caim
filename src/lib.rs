//! `cai-m`: matching over vendors (`v/`), accounts (`a/`), and profiles (`p/`).
//!
//! An offer (`model x vendor x account x access_path x quota_pools x price x zones`) is always
//! derived at runtime, never stored. Matching walks the declared tier ladder and candidate order
//! strictly without ranking logic.

pub mod data;
pub mod kinds;
pub mod order;
pub mod review;

pub use data::{
    Access, AccessPath, Account, AccountFloor, BillingForm, BriefVia, Catalog, InputKind,
    KindProfile, Model, Off, Offer, OfferFloor, PoolDecl, ProfileCandidate, ProfileOrder,
    TierProfile, TierSettings, Vendor, Zone, expand_argv_model_and_file, launch_for,
};
pub use kinds::{
    ALLOWED_MODALITIES, ALLOWED_ORIGINS, ALLOWED_SHAPES, KindEntry, filter_kinds_by_shape,
    load_kinds_vocab, validate_kinds_vocab,
};
pub use order::{
    Decision, MatchPlan, Order, OrderType, PoolCapacity, PriceLimit, Site, SkippedOffer,
    evaluate_pool_capacity, match_first, match_order, match_order_excluding,
    match_order_excluding_access, match_target, match_target_offer, offer_key_of,
};
pub use review::{
    MakerFamily, ReviewPlan, ReviewRequest, ReviewTier, is_land_verdict, plan_review,
};
