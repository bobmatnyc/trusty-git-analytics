Changed
- `trusty-audit distribute` now writes its install package to `~/trusty-audit` when no `--out` is given, and the crate sets `publish = false` so `cargo publish` refuses it. Pass `--out <dir>` to keep using a previous location; nothing moves an existing package (#345).
