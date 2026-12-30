//! End-to-end tests for the read-only `caim` CLI binary against the shared
//! catalogue fixture in `tests/common/`.

mod common;

use std::process::{Command, Output};

use common::{ACCESS, ACCOUNT, KIND, MODEL, NOW, POOL, VENDOR, dirs, write_catalogue};

fn run_caim(
    v: &std::path::Path,
    a: &std::path::Path,
    p: &std::path::Path,
    args: &[&str],
) -> Output {
    Command::new(env!("CARGO_BIN_EXE_caim"))
        .arg("--vendors")
        .arg(v)
        .arg("--accounts")
        .arg(a)
        .arg("--profiles")
        .arg(p)
        .args(args)
        .output()
        .expect("run caim binary")
}

#[test]
fn check_reports_fixture_counts() {
    let dir = tempfile::tempdir().unwrap();
    write_catalogue(dir.path(), true, KIND);
    let (v, a, p) = dirs(dir.path());

    let out = run_caim(&v, &a, &p, &["check"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("vendors: 1"), "{stdout}");
    assert!(stdout.contains("accounts: 1"), "{stdout}");
    assert!(stdout.contains("kinds: 1"), "{stdout}");
    assert!(stdout.contains("offers: 1"), "{stdout}");

    let out_json = run_caim(&v, &a, &p, &["--json", "check"]);
    assert_eq!(
        out_json.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(val["vendors"], 1);
    assert_eq!(val["accounts"], 1);
    assert_eq!(val["kinds"], 1);
    assert_eq!(val["offers"], 1);
}

#[test]
fn offers_lists_fixture_offer() {
    let dir = tempfile::tempdir().unwrap();
    write_catalogue(dir.path(), true, KIND);
    let (v, a, p) = dirs(dir.path());

    let out = run_caim(&v, &a, &p, &["offers"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "{stdout}");
    assert_eq!(
        lines[0],
        format!("{ACCOUNT} {MODEL} {ACCESS} pools=[{POOL}]")
    );

    let out_json = run_caim(&v, &a, &p, &["--json", "offers"]);
    assert_eq!(
        out_json.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let offers: Vec<serde_json::Value> = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(offers.len(), 1, "{offers:?}");
    assert_eq!(offers[0]["account"], ACCOUNT);
    assert_eq!(offers[0]["model"], MODEL);
    assert_eq!(offers[0]["access_id"], ACCESS);
    assert_eq!(offers[0]["vendor"], VENDOR);
    assert_eq!(offers[0]["quota_pools"], serde_json::json!([POOL]));

    let filtered = run_caim(
        &v,
        &a,
        &p,
        &["--json", "offers", "--kind", KIND, "--tier", "standard"],
    );
    assert_eq!(
        filtered.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    let filtered_offers: Vec<serde_json::Value> = serde_json::from_slice(&filtered.stdout).unwrap();
    assert_eq!(filtered_offers.len(), 1, "{filtered_offers:?}");
}

#[test]
fn match_unmetered_takes_and_keeps_state_dir_absent() {
    let dir = tempfile::tempdir().unwrap();
    write_catalogue(dir.path(), true, KIND);
    let (v, a, p) = dirs(dir.path());
    let state_dir = dir.path().join("nonexistent-state");
    let state_s = state_dir.to_str().unwrap();
    let now_s = NOW.to_string();

    let out = run_caim(
        &v,
        &a,
        &p,
        &[
            "match",
            "--kind",
            KIND,
            "--state-dir",
            state_s,
            "--now",
            &now_s,
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.starts_with("take "), "{stdout}");
    assert!(
        !state_dir.exists(),
        "dry-run match must not create state dir"
    );

    let out_json = run_caim(
        &v,
        &a,
        &p,
        &[
            "--json",
            "match",
            "--kind",
            KIND,
            "--state-dir",
            state_s,
            "--now",
            &now_s,
        ],
    );
    assert_eq!(
        out_json.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(plan["decision"]["action"], "take");
    assert_eq!(plan["decision"]["account"], ACCOUNT);
    assert_eq!(plan["decision"]["model"], MODEL);
    assert!(
        !state_dir.exists(),
        "dry-run match must not create state dir"
    );
}

#[test]
fn match_metered_without_observations_does_not_take() {
    let dir = tempfile::tempdir().unwrap();
    write_catalogue(dir.path(), false, KIND);
    let (v, a, p) = dirs(dir.path());
    let state_dir = dir.path().join("nonexistent-state");
    let state_s = state_dir.to_str().unwrap();
    let now_s = NOW.to_string();

    let out = run_caim(
        &v,
        &a,
        &p,
        &[
            "match",
            "--kind",
            KIND,
            "--state-dir",
            state_s,
            "--now",
            &now_s,
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.starts_with("no_eligible "), "{stdout}");
    assert!(
        !state_dir.exists(),
        "dry-run match must not create state dir"
    );

    let out_json = run_caim(
        &v,
        &a,
        &p,
        &[
            "--json",
            "match",
            "--kind",
            KIND,
            "--state-dir",
            state_s,
            "--now",
            &now_s,
        ],
    );
    assert_eq!(
        out_json.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_ne!(plan["decision"]["action"], "take");
    assert_eq!(plan["decision"]["action"], "no_eligible");
    assert!(
        !state_dir.exists(),
        "dry-run match must not create state dir"
    );
}

#[test]
fn review_pairs_across_maker_families() {
    let dir = tempfile::tempdir().unwrap();
    write_catalogue(dir.path(), true, KIND);
    let (v, a, p) = dirs(dir.path());

    // Muse builder on the routine tier: refused, and still exit 0 (a plan was produced).
    let out = run_caim(
        &v,
        &a,
        &p,
        &["review", "--builder", "go", "--tier", "routine"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.starts_with("refused "), "{stdout}");

    // Muse builder on the neon tier: the Neon pilot reviews it.
    let out_json = run_caim(
        &v,
        &a,
        &p,
        &["--json", "review", "--builder", "go", "--tier", "neon"],
    );
    assert_eq!(
        out_json.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(plan["plan"], "assign");
    assert_eq!(plan["reviewer"], "neon-google-plan");
    assert_eq!(plan["tier"], "neon");

    // Google builder on the routine tier: the notebook reviewer.
    let out = run_caim(
        &v,
        &a,
        &p,
        &["review", "--builder", "agy", "--tier", "routine"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.starts_with("assign reviewer=notebook-sonnet (claude) tier=routine"),
        "{stdout}"
    );

    // An unknown tier is a usage error, not a plan.
    let bad = run_caim(
        &v,
        &a,
        &p,
        &["review", "--builder", "go", "--tier", "bogus"],
    );
    assert_eq!(bad.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("bogus"), "{stderr}");
}

#[test]
fn review_parses_comma_separated_builders_without_catalogue() {
    // `review` reads no catalogue: empty directories are enough, and `--builders`
    // is one comma-delimited argument parsed into several makers.
    let dir = tempfile::tempdir().unwrap();
    let (v, a, p) = dirs(dir.path());

    // A Neon co-builder blocks the Neon reviewer even for a Muse primary builder.
    let out = run_caim(
        &v,
        &a,
        &p,
        &[
            "review",
            "--builder",
            "go",
            "--builders",
            "go,neon-high",
            "--tier",
            "neon",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.starts_with("refused "), "{stdout}");

    // The same list without the Neon co-builder assigns the Neon pilot.
    let out = run_caim(
        &v,
        &a,
        &p,
        &[
            "review",
            "--builder",
            "go",
            "--builders",
            "go,muse-go",
            "--tier",
            "neon",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout.trim(), "assign reviewer=neon-google-plan tier=neon");
}

#[test]
fn check_rejects_missing_vocab_kind_and_invalid_deadline_errors() {
    let bad_dir = tempfile::tempdir().unwrap();
    write_catalogue(bad_dir.path(), true, "unrelated-kind");
    let (bv, ba, bp) = dirs(bad_dir.path());

    let out = run_caim(&bv, &ba, &bp, &["check"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unrelated-kind"),
        "stderr must name offending kind: {stderr}"
    );

    let ok_dir = tempfile::tempdir().unwrap();
    write_catalogue(ok_dir.path(), true, KIND);
    let (ov, oa, op) = dirs(ok_dir.path());
    let state_dir = ok_dir.path().join("nonexistent-state");
    let state_s = state_dir.to_str().unwrap();
    let now_s = NOW.to_string();

    let bad_deadline = run_caim(
        &ov,
        &oa,
        &op,
        &[
            "match",
            "--kind",
            KIND,
            "--type",
            "deadline-then-upgrade",
            "--deadline",
            "not-a-date",
            "--state-dir",
            state_s,
            "--now",
            &now_s,
        ],
    );
    assert_eq!(
        bad_deadline.status.code(),
        Some(1),
        "stdout={}",
        String::from_utf8_lossy(&bad_deadline.stdout)
    );
    assert!(
        !state_dir.exists(),
        "dry-run match must not create state dir"
    );
}

#[test]
fn an_added_observer_field_is_passed_over_with_a_notice() {
    let dir = tempfile::tempdir().unwrap();
    write_catalogue(dir.path(), true, KIND);
    let (v, a, p) = dirs(dir.path());
    let file = a.join("acme-main.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        format!("{text}[pools.observer]\nkind = \"none\"\nadded = 1\n"),
    )
    .unwrap();

    let out = run_caim(&v, &a, &p, &["check"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr={stderr}");
    assert!(
        stderr.contains("notice: ") && stderr.contains("1 unknown field(s) in pools.0.observer"),
        "{stderr}"
    );
}
