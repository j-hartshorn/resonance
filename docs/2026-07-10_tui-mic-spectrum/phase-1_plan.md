# Plan: TUI shell with live mic spectrum — Phase 1: Shell

## Source
- Spec: `docs/2026-07-10_tui-mic-spectrum/spec.md`
- Phase: 1 — Shell

## Overall validation
- `cargo test` — all green (layout snapshots included).
- `cargo clippy -- -D warnings` and `cargo fmt --check` — clean.
- `cargo run` — full-screen four-panel skeleton per the spec wireframe; `q` exits with the terminal restored; shrinking below 80×24 shows the fallback message (manual).
- Panic restoration: with a temporary (uncommitted) `panic!` inserted after terminal setup, the terminal is restored and the panic message is readable (manual, task 2).

## Planning context
- Toolchain: cargo/rustc 1.92, edition 2024. Git repo already initialised (`a94643f`, docs and `.gitignore` tracked).
- `cargo-insta` not installed; snapshots are asserted by `cargo test` and accepted with `INSTA_UPDATE=always cargo test` (insta 1.48 rejects `accept` as an env-var value; it is only a cargo-insta subcommand).
- Phase 1 dependencies only (per AGENTS.md rung discipline): `ratatui`, `crossterm` (event-stream feature), `tokio`, `futures`, `anyhow`; dev: `insta`. `cpal`/`rustfft`/`ringbuf` arrive in their phases.
- Settings panel shows `device: -` until phase 3 supplies a real device name.

## Tasks

### Task 1: Project scaffold

**Files**
- Create: `Cargo.toml`
- Create: `src/main.rs` (hello placeholder)
- Modify: `.gitignore` (add Cargo entries, e.g. `/target`, if not present)

**Changes**
- Binary crate `resonance`, edition 2024; dependencies as listed in planning context, with tokio features `rt`, `macros`, `time` (current-thread runtime flavour to match).

**Tests**
- None (no behaviour yet).

**Verification**
- `cargo build`, `cargo test`, and `cargo run` (placeholder output) succeed.

### Task 2: The shell — layout, terminal lifecycle, event loop

One vertical slice: ends with the runnable full-screen shell, not an unwired renderer.

**Files**
- Create: `src/ui/mod.rs`, `src/ui/layout.rs`, `src/ui/room.rs`, `src/ui/menu.rs`, `src/ui/settings.rs`, `src/ui/input_panel.rs`, `src/app.rs`
- Modify: `src/main.rs`

**Changes**
- A pure top-level render function (frame in, widgets out) drawing the spec wireframe: Room (six seat positions on the hexagon — five hollow `○`, the local user as `◉ you` at bottom-centre), Call (`0/6 in session`, `[q] quit`), Settings (`device: -`), Input (empty).
- Proportions per the spec wireframe; below 80×24 renders the centred "terminal too small (min 80×24)" message instead.
- Raw mode + alternate screen entered via a guard that restores on drop; panic hook restores the terminal before the panic message prints.
- `tokio::select!` loop over a ~33 ms frame interval (draws the render function) and a `crossterm::EventStream` (`q` quits; resize handled by the next draw).

**Tests** (`src/ui/` unit tests, TestBackend + insta)
- 100×30 snapshot matches the blessed wireframe rendering.
- 79×24 and 80×23 render the fallback message (snapshot).
- Degenerate 0×0 does not panic.
- Terminal lifecycle itself is not automated (inherently interactive; PTY E2E out of scope per the spec) — covered by the manual checks below.

**Verification**
- `cargo test` green; snapshots reviewed against the spec wireframe before blessing.
- `cargo run`: skeleton appears, `q` exits cleanly, terminal usable afterwards; resize below minimum shows fallback.
- Panic restoration checked manually via a temporary uncommitted `panic!` after setup.
- `cargo clippy -- -D warnings`, `cargo fmt --check` clean.
