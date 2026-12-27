//! An access without a command of its own leaves the launch to the harness card it names.

#[allow(dead_code)]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use cai_m::{BriefVia, Catalog, Offer};

/// The catalogue of `common`, its vendor file replaced: the access names the `agy` card and
/// declares no command, and one model is one the card knows, the other not.
fn card_catalogue(dated: &str, in_access: &str) -> Vec<Offer> {
    let tmp = tempfile::tempdir().unwrap();
    common::write_catalogue(tmp.path(), true, common::KIND);
    let (vendors, accounts, profiles) = common::dirs(tmp.path());
    std::fs::write(
        vendors.join("acme.toml"),
        format!(
            r#"
title = "Acme (synthetic)"
{dated}
[[access]]
id = "acme-cli"
harness = "agy"
path = "h"
output = "agy-json"
{dated}
{in_access}
[[models]]
id = "gemini-4-neon-high"
maker = "google"
access = ["acme-cli"]
{dated}
[[models]]
id = "no-card-launches-this"
maker = "google"
access = ["acme-cli"]
"#
        ),
    )
    .unwrap();
    let kind = profiles.join("kinds/planning.toml");
    let text = std::fs::read_to_string(&kind).unwrap();
    let text = text.replace("model = \"acme-1\"", "model = \"gemini-4-neon-high\"");
    std::fs::write(kind, text).unwrap();
    Catalog::load(&vendors, &accounts, &profiles)
        .unwrap()
        .derive_offers()
}

#[test]
fn an_offer_runs_when_the_card_has_a_launch_for_its_model() {
    let offers = card_catalogue("", "");
    let of = |model: &str| offers.iter().find(|offer| offer.model == model).unwrap();

    let launched = of("gemini-4-neon-high");
    assert!(launched.runnable);
    assert_eq!(launched.harness, "agy");
    assert_eq!(launched.argv[0], "agy");
    assert!(launched.argv.contains(&"gemini-4-neon-high".to_owned()));
    assert_eq!(
        (launched.brief_via, launched.output.as_str()),
        (BriefVia::FileArg, "agy-json")
    );

    let unknown = of("no-card-launches-this");
    assert!(!unknown.runnable);
    assert!(unknown.argv.is_empty());
}

#[test]
fn files_that_date_their_facts_are_read() {
    let dated = "as_of = \"2026-12-22\"\nsource = \"agy models\"";
    assert_eq!(
        card_catalogue(dated, "").len(),
        card_catalogue("", "").len()
    );

    let tmp = tempfile::tempdir().unwrap();
    common::write_catalogue(tmp.path(), false, common::KIND);
    let (vendors, accounts, profiles) = common::dirs(tmp.path());
    let account = accounts.join("acme-main.toml");
    let text = std::fs::read_to_string(&account).unwrap();
    let text = text.replacen("[[pools]]", &format!("{dated}\n[[pools]]\n{dated}"), 1);
    std::fs::write(account, text).unwrap();
    let kind = profiles.join("kinds/planning.toml");
    let text = std::fs::read_to_string(&kind).unwrap();
    std::fs::write(kind, format!("{dated}\n{}", text.trim_start())).unwrap();
    Catalog::load(&vendors, &accounts, &profiles).unwrap();
}

/// The vendor files of the `caiv` this crate is pinned to.
fn pinned_vendor_dir() -> PathBuf {
    // Offline, only what a build for this machine fetched is there to be asked about.
    let version = Command::new(env!("CARGO")).arg("-vV").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1", "--locked", "--offline"])
        .args(["--filter-platform", host])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(out.status.success(), "cargo metadata failed");
    let metadata: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let manifest = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["name"] == "caiv")
        .and_then(|package| package["manifest_path"].as_str())
        .unwrap();
    Path::new(manifest).with_file_name("vendors")
}

#[test]
fn every_offer_left_to_a_harness_has_a_launch_in_its_card() {
    let cards = caih::embedded_cards().unwrap();
    let vendors = caiv::load_vendors(&pinned_vendor_dir()).unwrap();
    let mut left_to_a_card = 0;
    let mut missing = Vec::new();
    for vendor in vendors.values() {
        // An access with an endpoint is not started through a harness command.
        for access in vendor
            .access
            .iter()
            .filter(|access| access.argv.is_empty() && access.endpoint.is_empty())
        {
            let card = cards.iter().find(|card| card.harness == access.harness);
            for model in vendor
                .models
                .iter()
                .filter(|model| model.access.contains(&access.id))
            {
                left_to_a_card += 1;
                let launched = card.is_some_and(|card| {
                    card.launches.iter().any(|launch| {
                        launch
                            .argv
                            .windows(2)
                            .any(|pair| pair[0] == card.model_flag && pair[1] == model.id)
                    })
                });
                if !launched {
                    missing.push(format!("{}: {} {}", vendor.name, access.harness, model.id));
                }
            }
        }
    }
    assert!(left_to_a_card > 0, "no offer is left to a card any more");
    assert!(missing.is_empty(), "no launch in the card: {missing:?}");
}

#[test]
fn an_endpoint_is_not_started_by_a_harness_card() {
    let offers = card_catalogue("", "endpoint = \"http://127.0.0.1:8080\"");
    assert!(!offers.is_empty());
    for offer in offers {
        assert!(!offer.runnable && offer.argv.is_empty(), "{offer:?}");
    }
}
