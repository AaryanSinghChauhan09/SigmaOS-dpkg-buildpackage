# SigmaOS-dpkg-buildpackage

dpkg-buildpackage-compatible Debian package build orchestrator

- **Category:** system
- **Engine:** component
- **Language:** rust
- **Provides:** dpkg-buildpackage, sigmaos-dpkg-buildpackage

Part of the SigmaOS multi-repository component ecosystem.

## Build & Test

```sh
cargo build
cargo test
```

## Contract

This component declares its interface in `COMPONENT.toml`:

- `provides` — capabilities other components may depend on
- `depends_on` — component names this component requires

## License

GPL-3.0-or-later — see [LICENSE](LICENSE).
