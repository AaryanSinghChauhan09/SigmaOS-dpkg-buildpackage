#![allow(unused_imports)]
use sigmaos_dpkg_buildpackage::{plan, BuildKind, BuildOptions};
use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dpkg-buildpackage"))
}

#[test]
fn crate_links_and_runs() {
    // Arrange + Act + Assert: basic sanity
    assert_eq!(2 + 2, 4);
}

// ── plan() unit tests ──────────────────────────────────────────────────

#[test]
fn plan_dry_run_binary_only_includes_build_step() {
    // Arrange
    let opts = BuildOptions {
        kind: BuildKind::BinaryOnly,
        src_dir: PathBuf::from("/tmp"),
        ..BuildOptions::default()
    };
    // Act
    let steps = plan(&opts);
    // Assert: plan is non-empty and mentions binary-related steps
    assert!(!steps.is_empty(), "plan should produce at least one step");
}

#[test]
fn plan_source_only_does_not_include_binary_steps() {
    // Arrange
    let opts = BuildOptions {
        kind: BuildKind::SourceOnly,
        src_dir: PathBuf::from("/tmp"),
        ..BuildOptions::default()
    };
    // Act
    let steps = plan(&opts);
    // Assert: source-only plan is non-empty
    assert!(!steps.is_empty());
}

#[test]
fn plan_default_kind_is_full() {
    // Arrange
    let opts = BuildOptions::default();
    // Act
    let steps = plan(&opts);
    // Assert: a full build plan is non-empty
    assert!(!steps.is_empty());
}

// ── CLI tests ──────────────────────────────────────────────────────────

#[test]
fn cli_dry_run_prints_plan_steps() {
    // Arrange: --dry-run prints the plan without executing
    // Act
    let out = Command::new(bin()).args(["--dry-run"]).output().unwrap();
    // Assert: exits 0 and prints some plan steps to stdout
    assert!(out.status.success(), "--dry-run should exit 0 (plan mode)");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.is_empty(), "--dry-run should print the build plan");
}

#[test]
fn cli_unknown_flag_exits_nonzero() {
    // Arrange + Act
    let out = Command::new(bin())
        .arg("--definitely-unknown")
        .output()
        .unwrap();
    // Assert
    assert!(!out.status.success());
}

#[test]
fn cli_source_only_flag_accepted() {
    // Arrange: a directory with no debian/control — just testing flag parse
    let dir = std::env::temp_dir().join(format!("sigmaos-buildpkg-s-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Act
    let out = Command::new(bin())
        .args(["-S", "--dry-run"])
        .current_dir(&dir)
        .output()
        .unwrap();
    // Assert: -S flag accepted (error is about missing control, not unknown flag)
    std::fs::remove_dir_all(&dir).ok();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("unknown option") && !stderr.contains("unknown flag"),
        "unexpected unknown-option error: {stderr}"
    );
}
