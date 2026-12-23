# SigmaOS-dpkg-buildpackage — Current Working & Connection Status

## Component

- **Name:** SigmaOS-dpkg-buildpackage
- **Description:** dpkg-buildpackage-compatible Debian package build orchestrator
- **Manifest:** `COMPONENT.toml`
- **Agent rules:** `AGENTS.md`

## Working status

- Implementation: Rust crate (`src/lib.rs` + `src/main.rs`), real working code — no stubs.
- Verification gates: `cargo build`, `cargo test`, `cargo clippy -- -D warnings`, `cargo fmt --check`.
- Tests: `tests/integration_test.rs` — unit tests for the ported perl semantics (`perl_split_comma`, `BuildOptions`, `Opts` defaults) plus CLI smoke tests.
- Differential parity: 60/60 scenarios byte-identical against the installed dpkg 1.22.6 `dpkg-buildpackage` reference — stdout/stderr/exit codes plus artifact trees (`.deb`, `.dsc`, `.changes`, `.buildinfo`, source tarballs). Covers option parsing, `--build` type matrix, signing backends (`pgp`/`gpgv1`/`x509`/`sop`/`none`), `-us`/`-uc`/`-k`/`--signforce`, `--sanitize-env` (incl. vendor umask 022 + LC_COLLATE reset), `DEB_BUILD_OPTIONS`/`DEB_BUILD_PROFILES`/`DEB_BUILD_MAINT_OPTIONS`/`SOURCE_DATE_EPOCH` env handling. Remaining diffs are documented nondeterminism only (PGP armor timestamps, `Build-Date` wall clock).

## Contract

- Provides:  `dpkg-buildpackage`, `sigmaos-dpkg-buildpackage`
- Depends on:  
- Interconnect hook: `tools-sigmaos.sh`

## Connection status

- Part of the SigmaOS multi-repository component ecosystem; single `main` branch per repository.
- Cross-component wiring is declared in `COMPONENT.toml` ([contract] provides/depends_on) and exercised through `tools-sigmaos.sh`.
- Gaps and next milestones are tracked in `COMPONENT.toml` ([maturity]) and the project wiki.

## Debian-track readiness (agent guide)

This component ships as a `sigmaos-*` `.deb` in the `trixie-sigmaos` apt
overlay: `scripts/build-deb.sh` builds it, `tests/build-deb.sh` verifies
control fields/payload, and the `deb-lintian` CI job gates on lintian
errors. Open release gates before it is "ready to use" on installed
systems:

1. **Signed publish** — the `.deb` must be ingested into the
   `trixie-sigmaos` reprepro suite by `SigmaOS-pkgs-deb`
   (`publish-deb.sh`) with a maintainer-held GPG signing key
   (`SIGMAOS_DEB_SIGN_KEY` from CI secrets, never committed).
2. **Repo hosting** — the suite must be served over HTTPS and referenced
   via `SIGMAOS_DEB_REPO_URL` when building the Debian live image.
3. **Installed-system verification** — `apt install sigmaos-*` on a
   clean trixie system; `piuparts` install/upgrade and `autopkgtest`
   smoke (`--help`, exit codes) are still TODO in CI.
4. **Parity upkeep** — keep differential tests vs the reference tool
   current as Debian point releases land; bump `COMPONENT.toml`
   `next_milestone` when a gate flips.

## AI agent rules for future development

See `AGENTS.md` — it is the authoritative rule set (build/test gates, no-unsafe, AAA tests,
GPL-3.0-or-later, SigmaOS identity, no upstream references, fail-fast, secure defaults).

<!-- sigmaos-whats-next:begin -->

## What's next

- **Declared maturity:** `Implemented`
- **Next milestone:** broader fixture coverage (multi-binary, udeb, hooks); upstream feature gaps only
- **Test evidence:** cargo test (9 tests); 60/60 differential scenarios byte-identical vs dpkg 1.22.6 reference (streams, rc, artifact trees)
- Declared next milestone: broader fixture coverage (multi-binary, udeb, hooks); upstream feature gaps only
- Harden edge cases, extend differential tests against the reference behavior, and wire the component into the ISO image / dependent suites.
- Agent entry points: `AGENTS.md` (rules), `STATUS.md` (current state + fleet connections), `COMPONENT.toml` (contract), `wiki/` (full docs).

<!-- sigmaos-whats-next:end -->
