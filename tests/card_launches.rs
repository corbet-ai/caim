//! An access without a command of its own leaves the launch to the harness card it names.

#[allow(dead_code)]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use cai_m::{BriefVia, Catalog, Offer, launch_for};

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

/// A card of `harness` with these launches, each an id and the words of its command.
fn card_with(harness: &str, launches: &[(&str, &[&str])]) -> caih::HarnessCard {
    let cards = caih::embedded_cards().unwrap();
    let mut card = cards.into_iter().find(|c| c.harness == harness).unwrap();
    let sample = card.launches[0].clone();
    let launch = |&(id, argv): &(&str, &[&str])| caih::CardLaunch {
        id: id.into(),
        argv: argv.iter().map(|&word| word.into()).collect(),
        ..sample.clone()
    };
    card.launches = launches.iter().map(launch).collect();
    card
}

#[test]
fn the_launch_named_by_the_access_comes_first_and_none_is_picked_for_want_of_another() {
    let picked = |card: &caih::HarnessCard, access: &str, model: &str| {
        launch_for(card, access, model).map(|launch| launch.id.clone())
    };
    let card = card_with(
        "agy",
        &[
            ("one", &["tool", "--model", "m1"]),
            ("any", &["tool", "--model", "{model}"]),
            ("two", &["tool", "--model", "maker/m2"]),
        ],
    );
    assert_eq!(picked(&card, "any", "m1").as_deref(), Some("any"));
    assert_eq!(picked(&card, "one", "m1").as_deref(), Some("one"));
    // Without a launch of that name the one for exactly this model, also behind its provider.
    assert_eq!(picked(&card, "absent", "m1").as_deref(), Some("one"));
    assert_eq!(picked(&card, "absent", "m2").as_deref(), Some("two"));
    // A name that is part of another is another model, and a launch for any model is no way out:
    // it may lead to another provider.
    assert_eq!(picked(&card, "absent", "m"), None);
    assert_eq!(picked(&card, "one", "m3"), None);
    // The only launch of a card is meant for whatever comes.
    let card = card_with("agy", &[("any", &["tool", "{model}"])]);
    assert_eq!(picked(&card, "absent", "m3").as_deref(), Some("any"));
    let card = card_with("agy", &[]);
    assert_eq!(picked(&card, "any", "m1"), None);
}

#[test]
fn a_provider_named_in_the_access_is_never_changed() {
    let cards = caih::embedded_cards().unwrap();
    let card = cards.iter().find(|c| c.harness == "claude-free").unwrap();
    let model = "deepseek-ai/DeepSeek-V4.1-Flash-1017";
    for access in ["claude-free-modelscope", "claude-free-modelscope-ask"] {
        let launch = launch_for(card, access, model).unwrap();
        assert_eq!(launch.id, access);
        let has = |word: &str| launch.argv.iter().any(|arg| arg == word);
        assert!(has("modelscope") && !has("longcat"), "{:?}", launch.argv);
    }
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
                let launched =
                    card.is_some_and(|card| launch_for(card, &access.id, &model.id).is_some());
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
