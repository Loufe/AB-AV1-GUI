# Testing strategy

Pure Rust tests cover the reducer, shared folds, projections, and validation. Engine contracts also use real child processes and filesystem fixtures. Desktop tests exercise native widgets through the egui accessibility tree, plus the typed integration with the existing engine.

## Local checks

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo deny check bans licenses sources
cargo deny --target x86_64-unknown-linux-gnu check advisories
cargo deny --target x86_64-pc-windows-msvc check advisories
rumdl check . --deny-config-warnings
vale --glob='!{**/AGENTS.md,**/CLAUDE.md,docs/templates/*.md}' --minAlertLevel=error README.md docs
```

Rust tests use the production lint policy. Keep reusable JSON fixtures for domain decisions and process protocols. Run fixture tools against synthetic or anonymized inputs.

## Continuous integration

- [Rust](../.github/workflows/rust.yml) checks format, lints, and tests on Windows and Linux. Its dependency job checks bans, licenses and sources across the full graph. It checks advisories separately for each shipped target with all features enabled. Combining the targets would incorrectly include Linux dependencies of Windows-only crates.
- [Native media contract](../.github/workflows/media-contract.yml) exercises the official ab-av1 JSON protocol and real FFmpeg execution on Windows and Linux. Its media tools are test inputs.
- [Desktop artifacts](../.github/workflows/desktop-artifacts.yml) builds the native Windows and Linux binaries and stages their redistributable files. The Windows archive includes the media relay beside the executable.
  Both runners open and close the app twice with software OpenGL. The Windows runner adds Mesa to a temporary copy of the staged files and excludes it from the archive.
- [Documentation](../.github/workflows/docs.yml) checks Markdown, terminology, and readability.

## Desktop acceptance

Use a clean data directory. Start without media tools. Verify the missing-tool details and configure user-installed executables through Settings. Discover a representative folder, scan it, select a range, and queue both Analyze and Convert. Exercise keyboard-only navigation, pending block reorder, stop, and force stop. After restart, inspect durable outcomes in History. Check keyboard focus after replacing a folder. The desktop omits native screen reader integration. The native package and GPU path require a real desktop session.
