# Changelog

## Unreleased

### Added

- faithful port of dpkg-buildpackage 1.22.6: option parsing, DEB_BUILD_OPTIONS/PROFILES/MAINT_OPTIONS, vendor hooks (update-buildopts/buildprofiles/sanitize-environment incl. umask 022 + LC_COLLATE=C.UTF-8), build profiles, changelog parse, debian/control sanity, version_check, dpkg-architecture env import, OpenPGP backend selection + inline signing, BuildTypes state machine, rules-requires-root, hook/run_cmd pipeline, dpkg-source/checkbuilddeps/genbuildinfo/genchanges orchestration with perl `$?`/`$!` exit semantics; 60/60 differential scenarios byte-identical

- ship changelog.Debian.gz in .deb payload (2026-12-20, `c0be270`)
- add .deb packaging for the SigmaOS Debian overlay (2026-12-20, `b876d5b`)

### Fixed

- strip ELF payload and repair changelog test (2026-12-20, `c052d72`)
- reference common-licenses/GPL-3 in copyright (2026-12-20, `0596499`)
- --help prints usage to stdout and exits 0 (2026-12-15, `506ca77`)

### Changed

- place .changes via -O like real dpkg-buildpackage (2026-12-09, `563c6f9`)
- wire real dpkg-genbuildinfo/dpkg-genchanges steps (2026-12-09, `ce62ae1`)
- dpkg-buildpackage-compatible build orchestrator (2026-12-09, `a874b8c`)
