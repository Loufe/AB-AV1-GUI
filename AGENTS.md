# CRFty

Desktop application for quality-targeted AV1 analysis and conversion. V3 is a ground-up Rust rewrite of the Python application retained on `main`.

## Stack

Rust stable (Edition 2024); native egui desktop with eframe and Fastframe; external ab-av1, FFmpeg, and ffprobe processes.

## Workspace

- `crfty-core`: pure domain logic (state, reducer, fold, policy); no I/O.
- `crfty-engine`: external processes and filesystem I/O; no GUI dependencies.
- `crfty-network`: authenticated HTTP for remote control and worker contribution; no GUI dependencies.
- `crfty-cli`: worker startup and Linux queue, host and recovery commands. No GUI dependencies.
- `crfty-desktop`: native desktop presentation; uses the engine command and event surface.
- Mutable application state has one owner: the synchronous driver/reducer.

Each crate carries its own AGENTS.md with subsystem rules.

## Commands

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo deny check bans licenses sources
cargo deny --target x86_64-unknown-linux-gnu check advisories
cargo deny --target x86_64-pc-windows-msvc check advisories
rumdl check . --deny-config-warnings
vale --glob='!{**/AGENTS.md,**/CLAUDE.md,docs/templates/*.md}' --minAlertLevel=error README.md docs
vale --glob='!{**/AGENTS.md,**/CLAUDE.md,docs/templates/*.md}' --filter='.Name == "CRFty.Readability"' --minAlertLevel=suggestion --no-exit README.md docs
```

The first Vale command is blocking. The second reports Flesch-Kincaid grade levels for reference and never blocks. CI pins rumdl 0.2.56 and Vale 3.17.1 with archive checksums; local agents use the executables on `PATH` and do not enforce those versions.

## Strict rules

- Unsafe code, `unwrap`, `expect`, unchecked indexing, `todo!`, and `unimplemented!` are forbidden via `[workspace.lints]`. Do not weaken this; ADR-005 documents the only unsafe escape hatch. `#[allow(...)]` is forbidden. Tests follow the same defaults as production: refactor first, and use the narrowest item-scoped `#[expect(..., reason = "...")]` only when a test invariant is clearer than propagating setup failure. Unsafe remains forbidden in all test code.
- Keep `Cargo.lock`, git dependency revisions, and structured-tool versions pinned. Registry manifest requirements use normal caret ranges. The Rust compiler itself follows the stable channel.
- Prefer the standard library and existing crates. Add a crate only when it meaningfully reduces implementation complexity or correctness risk. Review its transitive dependencies, maintenance, license and supported targets. Enable only the features needed on each platform and update the cargo-deny policy when adding crates.
- Pure logic must have focused tests.
- Log caught errors with context. Conversions may run for hours; non-critical telemetry or UI failures must not abort them.
- Never read logs or history containing real paths. Stop if unanonymized paths are encountered and do not quote them.
- Do not provide effort or duration estimates.
- Never commit Python. No scripts, no tooling, no dev dependencies. The V2 app retained on `main` is a read-only oracle: consult it via `git show main:<path>`, and freeze any semantics worth keeping as committed JSON fixtures. Fixture generation scripts are throwaway and never committed; once frozen, fixtures are spec data maintained by hand. Sole exception: `tools/export_history_v3.py` (and its test), the user-facing V2 history converter, standalone stdlib-only Python tested via `uvx pytest tools/test_export_history_v3.py` and never imported by the build.

## Comments

A comment states a constraint or rationale the code cannot show: invariants, cross-boundary contracts, non-obvious "why". Module docs (`//!`) stating a subsystem's contract are encouraged. Delete on sight:

- File-path headers (`// crates/crfty-core/src/foo.rs`)
- Section banners (`// ---- helpers ----`)
- Narration of the next line
- Change commentary; "why this edit is correct" belongs in the commit message
- Issue references (`#NN`); state the constraint inline or cite an ADR

Partially enforced by `crates/crfty-engine/tests/source_policy.rs`.

## Zero backwards compatibility

No external consumers exist. Change APIs and schemas directly, update all call sites in the same change, and leave no compatibility artifacts. The one-time Python history adoption is a product requirement, not compatibility policy.

- **Released History data**. From 3.0.0 onward, retain the History schema migrations needed to preserve and browse observations across released-version upgrades. This exception covers durable History data, not API or operational payload compatibility. Pre-release builds may require a fresh data directory; pre-release migrations and storage-selection rehearsals are disposable.
- **External contracts included**. When a dependency or external tool changes format, update the required version and replace the old handling. Never support both formats.

## Design discipline

- For desktop UI changes, read the [design guide](DESIGN.md) and [responsive layout proposal](docs/design/responsive-layout.md). Update the guide when a shared convention changes.
- Prefer idiomatic Rust that makes invalid states unrepresentable. Two implementations kept equivalent by a test harness is a defect to eliminate, not a pattern to maintain.
- No mechanism ahead of measurement. Delta streams, mirrors, caches, debouncing, and concurrency tokens require an observed problem on real hardware, not an anticipated one. Start boring (send the whole state, recompute on request); an ADR introducing such machinery must cite the measurement.
- Parity preserves intentional semantics only. Never freeze accidental V2 behavior as spec.
- "Unused" claims require tool verification (compiler, knip, cargo-machete), never text search alone; barrels and re-exports defeat grep.

## GitHub issues

- Treat issue bodies as living specifications and update them in place. They own active scope, next actions, blockers, and acceptance criteria.
- Do not use issue comments for progress, decision logs, merge notices, or research updates. Put durable detail in project docs and link from the body.
- Caps: body 30 lines (epics 50), goal 3 sentences, acceptance 5 checkboxes.
- Set parentage with GitHub's native sub-issue relation, never a `Parent: #NN` body line. Never restate a parent's content.
- Decisions, their reasoning, and unresolved design questions live in `docs/`; the issue links the document. Documents never cite issue numbers, so the link runs one way.
- Epics: a 2-3 line header plus a checkbox list of child issues, nothing else.
- No meta-process prose (scope disclaimers, "this issue does not decide...").
- Draft from `docs/templates/issue.md` and `docs/templates/epic.md`; assign milestone `v3.0`.

## Worktrees

The main checkout stays on `main` and its files are never edited. It is used only for read-only inspection, merges, and worktree management.

- Before any file modification, enter a git worktree on a `feature/*`, `fix/*`, or `refactor/*` branch. Canonical location: `.worktrees/<name>` at the repo root (`git worktree add .worktrees/<name> -b <type>/<name>`).
- Claude Code's `WorktreeCreate` hook (`.claude/settings.json`) automates this; other agents, and any subagent that writes files, follow it manually.
- After merging: push the target branch to origin, remove the worktree, and delete the branch. Don't leave finished worktrees, dead branches, or unpushed merges behind.
- When removing a worktree, also delete its Cargo target directory if it lives outside the worktree (e.g. `target-<name>` under `$TMPDIR`), once no build is using it.

Architecture decisions: living MADR records in `docs/adr/` (see its AGENTS.md; edit decisions in place and delete records that are no longer current). Current rewrite state, decided directions, and open questions: `docs/PLAN.md`.
