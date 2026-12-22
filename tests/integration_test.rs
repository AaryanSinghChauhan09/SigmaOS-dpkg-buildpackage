#![allow(unused_imports)]
use sigmaos_dpkg_buildpackage::{perl_split_comma, BuildOptions, Opts};
use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dpkg-buildpackage"))
}

// ── perl_split_comma (perl split /,/ semantics) ────────────────────────

#[test]
fn perl_split_comma_drops_only_trailing_empties() {
    assert_eq!(perl_split_comma(""), Vec::<String>::new());
    assert_eq!(perl_split_comma("a,b"), vec!["a", "b"]);
    assert_eq!(perl_split_comma("a,,b"), vec!["a", "", "b"]);
    assert_eq!(perl_split_comma("a,"), vec!["a"]);
    assert_eq!(perl_split_comma("a,,"), vec!["a"]);
    assert_eq!(perl_split_comma(",a"), vec!["", "a"]);
}

// ── BuildOptions (Dpkg::BuildOptions port) ─────────────────────────────

#[test]
fn build_options_merge_and_query() {
    let mut o = BuildOptions::default();
    assert!(!o.has("parallel"));
    o.merge("parallel=4 nostrip", "test");
    assert!(o.has("parallel"));
    assert!(o.has("nostrip"));
    assert!(!o.has("nonexistent"));
}

#[test]
fn build_options_parallel_requires_digits() {
    let mut o = BuildOptions::default();
    // 'parallel=foo' is rejected (returns false, not stored)
    assert!(!o.set("parallel", Some("foo")));
    assert!(o.set("parallel", Some("8")));
    assert!(o.set("parallel", None));
}

#[test]
fn build_options_flag_keys_cannot_take_values() {
    let mut o = BuildOptions::default();
    // terse/noopt/nostrip/nocheck store no value even if '=x' given
    o.set("nostrip", Some("bogus"));
    assert!(o.has("nostrip"));
}

// ── Opts defaults ──────────────────────────────────────────────────────

#[test]
fn opts_default_has_all_hooks() {
    let o = Opts::default();
    for h in [
        "preinit",
        "init",
        "preclean",
        "source",
        "build",
        "binary",
        "buildinfo",
        "changes",
        "postclean",
        "check",
        "sign",
        "done",
    ] {
        assert!(o.hooks.contains_key(h), "missing hook {h}");
    }
    assert!(o.preclean);
    assert!(!o.postclean);
    assert!(o.checkbuilddep);
    assert_eq!(o.debian_rules, vec!["debian/rules".to_string()]);
}

// ── CLI smoke tests ────────────────────────────────────────────────────

#[test]
fn cli_help_exits_zero() {
    let out = Command::new(bin()).arg("--help").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Usage:"));
}

#[test]
fn cli_version_exits_zero() {
    let out = Command::new(bin()).arg("--version").output().unwrap();
    assert!(out.status.success());
}

#[test]
fn cli_unknown_flag_exits_nonzero() {
    let out = Command::new(bin())
        .arg("--definitely-unknown")
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn cli_no_args_in_empty_dir_fails_cleanly() {
    let dir = std::env::temp_dir().join(format!("sigmaos-buildpkg-e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(bin()).current_dir(&dir).output().unwrap();
    std::fs::remove_dir_all(&dir).ok();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panic"), "unexpected panic: {stderr}");
}
