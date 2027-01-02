# SigmaOS-dpkg-buildpackage

dpkg-buildpackage-compatible Debian package build orchestrator

**Status:** Implemented · stability `beta` · rust · GPL-3.0-or-later

## Component Contract

- **Provides:** `dpkg-buildpackage`, `sigmaos-dpkg-buildpackage`
- **Depends on:** none declared
- **Test evidence:** `cargo test (9 tests); 60/60 differential scenarios byte-identical vs dpkg 1.22.6 reference (streams, rc, artifact trees)`
- **Next milestone:** broader fixture coverage (multi-binary, udeb, hooks); upstream feature gaps only

## Overview

`dpkg-buildpackage`-compatible Debian package build orchestrator —
drives the real `dpkg-source`, `make -f debian/rules`,
`dpkg-genchanges`/`dpkg-genbuildinfo`, and optional `lintian` toolchain
to build `.deb`/`.dsc`/`.changes` artifacts from a `debian/` source tree.

- **Category:** system
- **Language:** Rust
- **Provides:** `dpkg-buildpackage`, `sigmaos-dpkg-buildpackage`

## Build kinds

| Flag | `BuildKind` | Produces |
|---|---|---|
| _(none)_ | `Full` | source package + binary packages + `.changes`/`.buildinfo` |
| `-b` | `BinaryOnly` | binary `.deb`s only |
| `-S` | `SourceOnly` | `.dsc` + orig tarball only |
| `-A` | `ArchAll` | arch-independent packages |
| `-B` | `ArchAny` | arch-dependent packages |

## Pipeline (`build()`)

1. Requires `debian/` in the source dir; resolves `out_dir` (default:
   parent of source dir).
2. Warns on missing `Build-Depends` parsed from `debian/control`
   (skippable with `--no-check-builddeps`).
3. `dpkg-source --before-build` (failure tolerated), then
   `dpkg-source -b` for `Full` builds.
4. `make -f debian/rules` (+ `binary`/`binary-arch`/`binary-indep`
   targets per kind).
5. `dpkg-genchanges`/`dpkg-genbuildinfo` with the matching `--build`
   type — a present-but-failing tool is a hard error, a missing one is
   a warning step.
6. `lintian` when `--lintian` is passed and the tool exists.
7. New artifacts (diffed against a pre-build directory snapshot) are
   reported in `BuildResult.artifacts`.

`plan()` returns the same steps as strings for `--dry-run`.

## CLI

```
dpkg-buildpackage [-b|-S|-A|-B] [-us|-uc] [--no-check-builddeps]
    [--no-buildinfo] [--lintian] [--dry-run] [-C dir | <srcdir>]
```

`-us`/`-uc` are accepted for upstream compatibility (signing is not
implemented). `-d` is parsed but ignored — distribution override is via
environment, not implemented.

## Packaging

`scripts/build-deb.sh` builds the binary with cargo and packs it as
`sigmaos-dpkg-buildpackage_<ver>_<arch>.deb` via `dpkg-deb` for the
SigmaOS Debian overlay (`SigmaOS-pkgs-deb`, suite `trixie-sigmaos`). The
binary installs as `/usr/bin/sigmaos-dpkg-buildpackage` — never the
upstream archive name — so it cannot collide with the corresponding
Debian package. `tests/build-deb.sh` verifies the package. Flags:
`--debug`, `--output=DIR`, `--version=VER` (default `0.1.0-1` from
`Cargo.toml`).

## Build & Test

```sh
cargo build
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

Part of the SigmaOS multi-repository component ecosystem.

## What's next

- Declared next milestone: broader fixture coverage (multi-binary, udeb, hooks); upstream feature gaps only
- Harden edge cases, extend differential tests against the reference behavior, and wire the component into the ISO image / dependent suites.
- Agent entry points: `AGENTS.md` (rules), `STATUS.md` (current state + fleet connections), `COMPONENT.toml` (contract), `wiki/` (full docs).

## See Also

- [SigmaOS-dpkg](https://github.com/AaryanSinghChauhan09/SigmaOS-dpkg) — dpkg database tools
- [SigmaOS-pkgs-deb](https://github.com/AaryanSinghChauhan09/SigmaOS-pkgs-deb) — Debian overlay packages
- [SigmaOS-build-system](https://github.com/AaryanSinghChauhan09/SigmaOS-build-system) — reproducible build system
- [SigmaOS-ISO](https://github.com/AaryanSinghChauhan09/SigmaOS-ISO) — Debian live image + installer

## Links

- [Repository](https://github.com/AaryanSinghChauhan09/SigmaOS-dpkg-buildpackage)
- [README](../README.md) · [AGENTS](../AGENTS.md) · [COMPONENT.toml](../COMPONENT.toml)
- [SigmaOS Fleet Registry](https://github.com/AaryanSinghChauhan09/SigmaOS)
- [SigmaOS Documentation](https://github.com/AaryanSinghChauhan09/SigmaOS/wiki)
