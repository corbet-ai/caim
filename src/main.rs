use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use cai_m::{
    Catalog, Decision, Order, OrderType, PriceLimit, ReviewPlan, ReviewRequest, ReviewTier, Zone,
    match_order, plan_review,
};
use cais::{Ledger, default_state_dir, now_secs};
use clap::{Parser, Subcommand};
use serde::Serialize;

/// Read-only matching CLI over declared vendor (`v/`), account (`a/`), and profile (`p/`) data.
#[derive(Parser)]
#[command(name = "caim", version)]
struct Cli {
    /// Directory of vendor declarations (`v/`).
    #[arg(long, global = true, default_value = "v")]
    vendors: PathBuf,
    /// Directory of account declarations (`a/`).
    #[arg(long, global = true, default_value = "a")]
    accounts: PathBuf,
    /// Directory of profile declarations (`p/`).
    #[arg(long, global = true, default_value = "p")]
    profiles: PathBuf,
    /// Emit JSON output.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Load and validate the catalogue, reporting counts.
    Check,
    /// Derive and print executable offers (never stored on disk).
    Offers {
        /// Filter to a single kind profile.
        #[arg(long)]
        kind: Option<String>,
        /// Filter to a single tier id.
        #[arg(long)]
        tier: Option<String>,
    },
    /// Evaluate an order dry-run without reserving slots, contacting providers, or fabricating observations.
    Match {
        /// Order kind id.
        #[arg(long)]
        kind: String,
        /// Requested tier id (defaults to the kind's declared default_tier).
        #[arg(long)]
        tier: Option<String>,
        /// Order type: now-any-tier, this-tier-wait, or deadline-then-upgrade.
        #[arg(long = "type", value_parser = parse_order_type, default_value = "now-any-tier")]
        order_type: OrderType,
        /// Confidentiality zone: public, private, or confidential.
        #[arg(long, value_parser = parse_zone, default_value = "public")]
        zone: Zone,
        /// Price ceiling: free-only, included-only, nothing-extra, any, or max:N (USD per Mtok).
        #[arg(long, value_parser = parse_price_limit, default_value = "any")]
        price_limit: PriceLimit,
        /// Optional RFC 3339 deadline (passed through untouched to matching).
        #[arg(long)]
        deadline: Option<String>,
        /// Require tool support.
        #[arg(long)]
        tools: bool,
        /// Minimum context window in tokens.
        #[arg(long)]
        min_context: Option<u64>,
        /// State directory for read-only ledger snapshot; defaults via `cais::default_state_dir`
        /// (`$XDG_STATE_HOME/cai`, then `$HOME/.local/state/cai`, else `.cai-state`; read-only, never created).
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Override current Unix epoch seconds (defaults to `cais::now_secs()`).
        #[arg(long)]
        now: Option<u64>,
    },
    /// Choose a reviewer for a build without contacting any reviewer or taking a slot.
    Review {
        /// Primary builder maker name.
        #[arg(long)]
        builder: String,
        /// Every maker that touched the chain, comma separated.
        #[arg(long, value_delimiter = ',')]
        builders: Vec<String>,
        /// Review tier: routine, critical, or neon.
        #[arg(long, value_parser = parse_review_tier)]
        tier: ReviewTier,
    },
}

#[derive(Serialize)]
struct CheckCounts {
    vendors: usize,
    accounts: usize,
    kinds: usize,
    offers: usize,
}

fn parse_order_type(raw: &str) -> Result<OrderType, String> {
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).map_err(|err| {
        format!("invalid order type {raw:?} (expected now-any-tier|this-tier-wait|deadline-then-upgrade): {err}")
    })
}

fn parse_zone(raw: &str) -> Result<Zone, String> {
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).map_err(|err| {
        format!("invalid zone {raw:?} (expected public|private|confidential): {err}")
    })
}

fn parse_price_limit(raw: &str) -> Result<PriceLimit, String> {
    if let Some(num) = raw.strip_prefix("max:") {
        let value: f64 = num
            .parse()
            .map_err(|err| format!("invalid price limit {raw:?}: {err}"))?;
        if !value.is_finite() || value < 0.0 {
            return Err(format!(
                "invalid price limit {raw:?}: expected non-negative finite number"
            ));
        }
        return Ok(PriceLimit::MaxUsdPerMtok(value));
    }
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).map_err(|err| {
        format!("invalid price limit {raw:?} (expected free-only|included-only|nothing-extra|any|max:N): {err}")
    })
}

fn parse_review_tier(raw: &str) -> Result<ReviewTier, String> {
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).map_err(|err| {
        format!("invalid review tier {raw:?} (expected routine|critical|neon): {err}")
    })
}

fn print_review_plan(plan: &ReviewPlan) {
    match plan {
        ReviewPlan::Assign { reviewer, tier } => println!("assign reviewer={reviewer} tier={tier}"),
        ReviewPlan::Refused { reason } => println!("refused reason={reason}"),
    }
}

fn print_decision(decision: &Decision) {
    match decision {
        Decision::Take {
            tier,
            account,
            model,
            pool,
            pools,
        } => {
            println!(
                "take tier={tier} account={account} model={model} pool={} pools=[{}]",
                pool.as_deref().unwrap_or("-"),
                pools.join(",")
            );
        }
        Decision::Upgrade {
            from_tier,
            to_tier,
            account,
            model,
            pool,
            pools,
        } => {
            println!(
                "upgrade from_tier={from_tier} to_tier={to_tier} account={account} model={model} pool={} pools=[{}]",
                pool.as_deref().unwrap_or("-"),
                pools.join(",")
            );
        }
        Decision::Wait {
            tier,
            earliest_reset_at,
            reason,
        } => {
            println!(
                "wait tier={tier} earliest_reset_at={} reason={reason}",
                earliest_reset_at.as_deref().unwrap_or("-")
            );
        }
        Decision::NoEligible { reason } => {
            println!("no_eligible reason={reason}");
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        // Pure decision: reads no catalogue, takes no slot, touches no ledger.
        Cmd::Review {
            builder,
            builders,
            tier,
        } => {
            let plan = plan_review(&ReviewRequest {
                builder,
                builders,
                tier,
            });
            if cli.json {
                println!("{}", serde_json::to_string(&plan)?);
            } else {
                print_review_plan(&plan);
            }
        }
        command => {
            let cat = Catalog::load(&cli.vendors, &cli.accounts, &cli.profiles)?;
            run_catalog(&cat, command, cli.json)?;
        }
    }
    Ok(())
}

fn run_catalog(cat: &Catalog, command: Cmd, json: bool) -> Result<()> {
    match command {
        Cmd::Check => {
            let offers = cat.derive_offers();
            let counts = CheckCounts {
                vendors: cat.vendors.len(),
                accounts: cat.accounts.len(),
                kinds: cat.kinds.len(),
                offers: offers.len(),
            };
            if json {
                println!("{}", serde_json::to_string(&counts)?);
            } else {
                println!(
                    "vendors: {} accounts: {} kinds: {} offers: {}",
                    counts.vendors, counts.accounts, counts.kinds, counts.offers
                );
            }
        }
        Cmd::Offers { kind, tier } => {
            let offers = cat.offers_for_profile(kind.as_deref(), tier.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&offers)?);
            } else {
                for offer in offers {
                    println!(
                        "{} {} {} pools=[{}]",
                        offer.account,
                        offer.model,
                        offer.access_id,
                        offer.quota_pools.join(",")
                    );
                }
            }
        }
        Cmd::Match {
            kind,
            tier,
            order_type,
            zone,
            price_limit,
            deadline,
            tools,
            min_context,
            state_dir,
            now,
        } => {
            let order = Order {
                kind,
                tier,
                order_type,
                deadline,
                zone,
                price_limit,
                tools,
                min_context_tokens: min_context,
                exclude_makers: Vec::new(),
                not_maker: None,
                runnable_only: true,
                units: 1.0,
                holder: "dry-run".into(),
            };
            let ledger = Ledger::new(default_state_dir(state_dir.as_deref()));
            let now_epoch = now.unwrap_or_else(now_secs);
            let plan = match_order(cat, &order, &[], &ledger, now_epoch)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&plan)?);
            } else {
                print_decision(&plan.decision);
            }
        }
        Cmd::Review { .. } => unreachable!("review is handled before catalogue loading"),
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return if err.exit_code() == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            };
        }
    };
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("caim: {err:#}");
            ExitCode::from(1)
        }
    }
}
