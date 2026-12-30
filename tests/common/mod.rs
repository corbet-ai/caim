//! Shared self-contained catalogue fixture for `caim` integration tests.
//!
//! Writes a minimal `v/` + `a/` + `p/` tree into a tempdir: one vendor with one
//! access and one model, one free account with one pool, one kind with one tier
//! and one candidate, and one further kind of work in `p/kinds.toml`. Field
//! names follow the `deny_unknown_fields` types in `src/data.rs` / `src/kinds.rs`.

use std::path::Path;

pub const NOW: u64 = 1_800_000_000;
pub const KIND: &str = "planning";
pub const VENDOR: &str = "acme";
pub const ACCOUNT: &str = "acme-main";
pub const ACCESS: &str = "acme-cli";
pub const MODEL: &str = "acme-1";
pub const POOL: &str = "acme-main/plan";

/// Write the minimal catalogue under `root` (`v/`, `a/`, `p/`).
/// `unmetered` selects the pool form; `kind` is the work the candidate is
/// declared for (a word nobody knows is refused when the catalogue is loaded).
pub fn write_catalogue(root: &Path, unmetered: bool, kind: &str) {
    let (v, a, p_kinds) = (root.join("v"), root.join("a"), root.join("p/kinds"));
    for d in [&v, &a, &p_kinds] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(
        v.join("acme.toml"),
        r#"
title = "Acme (synthetic)"
[[access]]
id = "acme-cli"
path = "h"
tools = true
output = "text"
timeout_secs = 600
argv = ["acme", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "acme-1"
maker = "acme"
context_tokens = 128000
access = ["acme-cli"]
"#,
    )
    .unwrap();
    std::fs::write(
        a.join("acme-main.toml"),
        format!(
            r#"
title = "Acme main (synthetic)"
vendor = "acme"
form = "free"
zones = ["public"]
enabled_access = ["acme-cli"]
[[pools]]
id = "acme-main/plan"
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = {unmetered}
"#
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("p/order.toml"),
        "account_order = [\"acme-main\"]\n",
    )
    .unwrap();
    std::fs::write(
        p_kinds.join(format!("{kind}.toml")),
        format!(
            r#"
kind = "{kind}"
default_tier = "standard"
[[tiers]]
id = "standard"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "acme-main"
model = "acme-1"
access = "acme-cli"
"#
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("p/kinds.toml"),
        r#"
[[kind]]
id = "acme-work"
label = "Work of Acme"
shape = "generate"
modalities_in = ["text"]
modalities_out = ["text"]
origin = "ours"
why = "A kind of work of one's own."
"#,
    )
    .unwrap();
}

/// Paths of the catalogue dirs under `root`.
pub fn dirs(root: &Path) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    (root.join("v"), root.join("a"), root.join("p"))
}
