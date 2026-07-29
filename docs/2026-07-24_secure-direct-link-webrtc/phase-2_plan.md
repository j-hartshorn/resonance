# Plan: Secure direct-link WebRTC voice — Phase 2: TUI direct link and plaintext retirement

## Source

- Spec: `docs/2026-07-24_secure-direct-link-webrtc/spec.md`, Phase 2

## Acceptance criteria

- The default no-argument TUI starts capture and live playback, exposes `[l]` and `[j]`, and has no file-playback interpretation.
- `[l]` mints once, immediately shows the full capability, starts a one-second asynchronous `pbcopy` attempt without a shell, and visibly reports copy success or failure. At most one copy job exists; repeated `[l]` cancels and reaps it before recopying the exact cached link, including after peer loss.
- `[j]` opens a focused edit modal supporting typed input and bracketed paste. The buffer retains at most 512 UTF-8 bytes and atomically rejects an over-limit insertion or paste. Enter trims outer ASCII whitespace before validation; invalid input stays editable and changes no role. Escape cancels without side effects.
- Submitting a valid link destroys any prior minter authority or joiner attempt before becoming the new joiner. `[l]` and `[j]` are unavailable while securely connected, with the two-peer limitation explained.
- The TUI visibly distinguishes listening, connecting, securely connected, relistening, redialling, unreachable, rejected, timed out, and `Room is full (2/2)`. It displays a peer address only after authenticated secure readiness.
- The minter drops only the failed attempt and relistens immediately with the same capability. The joiner creates fresh attempts and redials retryable loss or `busy` using 250 ms exponential backoff, capped at five seconds with ±20% jitter; terminal initial failures stop as specified.
- Captured audio is dropped outside secure readiness. Mute, seats `0`/`1`, selected remote identity, and clean shutdown continue through the Phase 1 direct handle.
- The interactive `--input-file` TUI and `[p]` control are removed. `--input-file FILE... --render-to OUTPUT` remains as the hardware-free audio test frontend.
- `--port`, `--peer`, `--seat`, raw protocol v3, plaintext ping/session state, the raw worker, scripted raw-peer tests, and legacy network snapshots are deleted. Secure headless mint/join remains supported and green; active testing, decision, and TODO documents describe only current behaviour.
- The release binary has no supported unencrypted network mode.

## Overall validation

Automated gate:

```text
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --release --test direct_link_e2e -- --test-threads=1
cargo tree -e features -i str0m
```

Expected: controller, modal, clipboard-adapter, recovery, UI snapshot, secure protocol, real-loopback, CLI, offline-render, and release secure-headless tests pass; `str0m` retains the approved feature profile.

Retirement audit:

```text
test ! -e src/net/protocol.rs
test ! -e src/net/session.rs
test ! -e src/net/thread.rs
test ! -e tests/headless_e2e.rs
! find src/ui/snapshots \
  -name 'resonance__ui__layout__tests__wide_network_*.snap' \
  -print -quit | grep -q .

! rg -n \
  -e '--port' \
  -e '--peer' \
  -e '--seat' \
  -e 'Launch::Network' \
  -e 'Launch::Playback' \
  -e 'net::protocol' \
  -e 'net::session' \
  -e 'net::thread' \
  -e 'NetworkHandle' \
  -e 'PeerEvent' \
  -e 'protocol v3' \
  -e 'encode_ping' \
  -e 'seat_conflict_message' \
  -e "KeyCode::Char\\('p'\\)" \
  src tests Cargo.toml
```

Expected: no legacy raw transport, interactive file-playback launch, or `[p]` control remains. Historical dated specs and research are intentionally excluded.

Manual three-host IPv4 LAN TUI smoke:

1. In Host A's TUI terminal, launch `sh -c 'echo $$ > /tmp/resonance-a.pid; exec target/release/resonance'`. In a second Host A control shell, run `A_PID=$(cat /tmp/resonance-a.pid)` and verify `kill -0 "$A_PID"`. Launch `target/release/resonance` normally on Host B.
2. Host A presses `[l]`; verify modal, clipboard status, and stable repeated link.
3. Host B presses `[j]`, pastes, connects, exchanges audio and mute state, and displays the authenticated address.
4. From Host A's control shell, run `kill -STOP "$A_PID"`; wait until B reports redialling, then run `kill -CONT "$A_PID"`. Verify A relistens with the exact link and B reconnects automatically.
5. Launch `target/release/resonance` on Host C, try A's retained link while A and B are connected, and verify `Room is full (2/2)`.
6. Stop A again from its control shell. While B is visibly redialling, have C press `[l]` to switch from the failed joiner to minter, paste C's new link into B, and verify B destroys the old attempt and connects to C. Run `kill -CONT "$A_PID"` for cleanup.

Expected: visible statuses match each transition, no pre-readiness peer or audio appears, and quitting joins workers cleanly.

## Planning context

- Phase 1's narrow direct handle is introduced in `phase-1_plan.md:162-168`; Phase 2 must first inspect the landed interface, then extend it rather than create a parallel runtime.
- The live playout ring has a single producer. The TUI therefore uses one idle-capable direct worker for its lifetime: media rings stay attached while role commands replace only capability, listener, and attempt state. The direct-session module above it owns product role and recovery policy.
- `src/app.rs:54-80,127-137,327-342` owns one startup-fixed raw network handle. Replace that raw projection with the approved direct-session module; keep transport internals behind the Phase 1 handle.
- `src/app.rs:219-295,490-527` currently routes only key presses. Crossterm 0.29 exposes `Event::Paste`, but bracketed paste must be explicitly enabled and paired with disable on every exit (`crossterm-0.29.0/src/event.rs:30-62,415-449`).
- `src/main.rs:143-183` already has the eager live-playback composition needed by the default call-ready TUI. Move that composition behind one call-startup seam with private fake factories, so tests prove output opens before any key action without touching hardware; do not invent another output pipeline.
- Interactive and offline playback have separate entry points at `src/audio/playback.rs:228-301` and `src/audio/playback.rs:303-324`; deleting `Playback::start` need not remove `start_live` or `render_to_file`.
- `src/ui/layout.rs:34-47,124-158` projects copied view state into small widgets, while `TestBackend` snapshots cover complete layouts. Add direct status and modal view data there; keep secrets and role mutation out of widgets.
- `src/ui/controls.rs:7-33` currently chooses between playback and raw-network controls. Removing interactive playback lets it become the single communication control surface.
- Async `pbcopy` needs Tokio's process feature. Its adapter writes the cached link to piped stdin, explicitly kills and awaits reaping on timeout or cancellation, uses kill-on-drop only as a safety net, and maps every failure to a visible non-secret result.
- Recovery policy receives controlled time and deterministic jitter samples in tests. Actual TCP, ICE, DTLS, and output deadlines stay inside the Phase 1 worker.
- Raw deletion is safe only after Phase 1's shared media extraction: delete `src/net/protocol.rs`, `src/net/session.rs`, `src/net/thread.rs`, and `tests/headless_e2e.rs`; retain `src/net/peer_audio.rs`, `src/net/direct/**`, secure headless files, and `tests/direct_link_e2e.rs`.
- `docs/testing.md:16-41`, `docs/decisions.md:49-63`, and `TODO.md:18-37` remain active descriptions of raw or temporary playback behaviour and must be updated with the retirement commit. Dated specs and research remain historical.

## Tasks

Phase 2 is one vertical PR. Individual tasks are coherent red-green commits and each ends in one `git commit --signoff`.

### Task 1: Retire interactive file-playback launch

**Changes** — Make `--input-file` valid only with `--render-to`; remove the interactive playback launch variant, hardware playback constructor, and startup branch. Keep offline rendering unchanged.

**Tests** (`src/cli.rs`, unit; `tests/cli.rs`, binary; `src/audio/playback.rs`, unit) — Red first on `--input-file` without `--render-to` reporting the final usage error. Retain multi-input ordering, bounds, decode/write failures, spatial rendering, and exact offline output coverage.

**Files** — Modify: `src/cli.rs`, `src/main.rs`, `src/audio/playback.rs`, `tests/cli.rs`.

**Verification** — `cargo test cli::tests && cargo test audio::playback && cargo test --test cli` — interactive playback is absent and offline rendering remains green.

### Task 2: Remove playback-only TUI presentation

**Changes** — Delete `[p]`, file names, file voice rows, and playback-specific control/settings states. Retain output visualisation, output error and latency, live rendering, AEC, and spatial/centred/dry switching.

**Tests** (`src/app.rs`, unit; `src/ui/controls.rs`, `src/ui/layout.rs`, `src/ui/participants.rs`, `src/ui/settings.rs`, widget/snapshot) — Red first on the absent `[p]` and file rows. Preserve live render-mode, output visualisation, AEC-reference, and output-error behaviour.

**Files** — Modify: `src/app.rs`, `src/ui/controls.rs`, `src/ui/layout.rs`, `src/ui/participants.rs`, `src/ui/settings.rs`. Delete: `src/ui/snapshots/resonance__ui__layout__tests__wide_playback_controls_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_playback_settings_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_playback_mic_error_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_playback_output_error_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_playback_both_errors_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__stacked_playback_amplitude_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__stacked_playback_amplitude_mic_error_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__stacked_playback_amplitude_output_error_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__stacked_playback_amplitude_both_errors_layout.snap`. Create the same nine paths with `playback` replaced by `output`.

**Verification** — `cargo test app::tests && cargo test ui::` — only communication-relevant TUI behaviour remains.

### Task 3: Make the direct worker idle-capable

**Changes** — Extend the Phase 1 worker so one TUI-lifetime thread owns media rings while role commands replace only minter, joiner, listener, and attempt state. Preserve Phase 1 one-shot headless adapters and shutdown behaviour.

**Tests** (`src/net/direct/runtime.rs`, real-loopback integration; `src/headless/direct.rs`, unit) — Red first on `Idle → Minter → Idle → Joiner` without replacing media rings. Then cover command ordering, old-role destruction, stale-attempt isolation, worker errors, bounded shutdown, and unchanged headless lifecycle.

**Files** — Modify: `src/net/direct/runtime.rs`, `src/net/direct/mod.rs`, `src/headless/direct.rs`.

**Verification** — `cargo test net::direct::runtime && cargo test headless::direct` — role replacement reuses one media-owning worker and Phase 1 stays green.

### Task 4: Add the minter application role

**Changes** — Add the deep direct-session module above the worker. It owns `Idle` and `Minter`, cached capability, stable repeated minting, connected action eligibility, secret-free status projection, and shutdown. Recovery remains for Task 8.

**Tests** (`src/net/direct/session.rs`, unit with private worker fake; real runtime integration) — Red first on repeated mint returning the exact cached string without another worker command. Then cover mint failure leaving `Idle`, role cleanup, listener retention, connected disablement, status projection, and shutdown.

**Files** — Create: `src/net/direct/session.rs`. Modify: `src/net/direct/mod.rs`.

**Verification** — `cargo test net::direct::session` — minter authority and idempotence are isolated behind one small interface.

### Task 5: Add bounded clipboard and link-display modal

**Changes** — Add the read-only link modal and an owned asynchronous `pbcopy` job. Pipe the exact link without a shell, permit at most one child, enforce the one-second production deadline, explicitly kill and reap on timeout or cancellation, and expose copying, copied, or failed state without logging the link. Enable Tokio process support.

**Tests** (`src/clipboard.rs`, adapter unit/integration; `src/ui/link_modal.rs`, widget/snapshot) — Red first on full-link and clipboard-status rendering. Cover copy success, missing executable, non-zero exit, write failure, timeout kill/reap, explicit cancellation/reap, drop safety, narrow/tiny layouts, and secret-free errors using short private test limits.

**Files** — Create: `src/clipboard.rs`, `src/ui/link_modal.rs`. Modify: `src/main.rs`, `src/ui/mod.rs`, `src/ui/layout.rs`, `src/ui/snapshots/*.snap`, `Cargo.toml`, `Cargo.lock`.

**Verification** — `cargo test clipboard && cargo test ui::link_modal` — copy attempts are bounded and the full-link fallback always renders.

### Task 6: Ship secure TUI minting

**Changes** — Extract call-ready startup composition, then make the default no-argument TUI eagerly start capture, live playback, BRIRs, the idle worker, and direct session before entering the terminal loop. Route `[l]` through mint, show, and copy; reuse the cached link; render idle, listening, and securely connected states; carry mute through the direct handle; and explain connected two-peer disablement. Remove the raw TUI launch while retaining raw headless temporarily.

**Tests** (`src/call.rs`, hardware-free composition unit; `src/app.rs`, unit with direct-session rig; `src/cli.rs`, unit; `src/ui/*.rs`, widget/snapshot; `tests/cli.rs`, binary) — Red first with a fake-factory trace proving a no-argument call starts both capture and live playback before worker or terminal/app entry. Inject output failure and prove it is exposed after the capture attempt but before worker or terminal startup. Then cover `[l]` from idle, repeated `[l]`, mint failure, modal dismissal, asynchronous copy updates, repeated-action cancellation/reaping before recopy, connected disablement, secure peer announcement/address, mute, shutdown cancellation/reaping, role shutdown, and the raw TUI grammar becoming unavailable.

**Files** — Create: `src/call.rs`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_idle_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_listening_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_connected_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_self_muted_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_peer_muted_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_settings_layout.snap`. Delete: `src/ui/snapshots/resonance__ui__layout__tests__wide_network_waiting_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_network_announced_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_network_gone_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_network_self_muted_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_network_peer_muted_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_network_seats_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_network_settings_layout.snap`. Modify: `src/cli.rs`, `src/main.rs`, `src/app.rs`, `src/ui/controls.rs`, `src/ui/layout.rs`, `src/ui/participants.rs`, `src/ui/settings.rs`, `tests/cli.rs`.

**Verification** — `cargo test call && cargo test --bin resonance && cargo test --test cli && cargo test net::direct::session` — hardware-free startup proof and the public TUI minting rung pass without a raw TUI path.

### Task 7: Ship secure TUI joining and role switching

**Changes** — Extend the session with `Joiner`; widen the link modal to focused editing with typed insertion, cursor movement, deletion, and bracketed paste. Retain at most 512 UTF-8 bytes; reject an insertion or complete paste that would exceed the byte bound atomically, leaving the buffer unchanged with a visible error. Enter trims outer ASCII whitespace before validation; Escape cancels. Validate first, then cancel and reap any copy job before atomically replacing the old role. Own bracketed-paste enablement with a guard that disables it on normal return, error, and panic unwind.

**Tests** (`src/net/direct/session.rs`, unit/integration; `src/app.rs`, event-routing and terminal-guard unit; `src/ui/link_modal.rs`, widget/snapshot) — Red first on invalid submission preserving the exact minter role and link. Then cover typing, paste, UTF-8 cursor edits, atomic typed/paste overlength rejection, focused-key isolation, cancellation, outer whitespace, copy cancellation/reaping before a valid role change, valid minter-to-joiner transition, reconnecting-target replacement, connected disablement, and recorded disable commands after normal return, event/app error, and caught panic unwind.

**Files** — Modify: `src/net/direct/session.rs`, `src/app.rs`, `src/ui/link_modal.rs`, `src/ui/controls.rs`, `src/ui/layout.rs`, `src/ui/snapshots/*.snap`.

**Verification** — `cargo test net::direct::session && cargo test app::tests && cargo test ui::link_modal` — joining is non-destructive until validation and terminal input state is restored.

### Task 8: Add role-based recovery and complete status

**Changes** — Add minter relisten and joiner fresh-attempt redial policy with controlled time and jitter. Project every approved status and the authenticated selected address; keep audio dropped outside readiness. Initial unreachable or timed-out joins stop; recovery failures and `busy` retry; `full` and rejected stop.

**Tests** (`src/net/direct/session.rs`, deterministic unit; `src/net/direct/runtime.rs`, real-loopback integration; `src/app.rs`, controller unit; `src/ui/participants.rs`, widget/snapshot) — Red first on 250 ms doubling, five-second cap, ±20% bounds, and reset on target replacement. Then cover same-link relisten, fresh joiner attempts, reservation reopening, busy retry, first-secure-ready winner, connected full, identity gating, no disconnected audio, and clean shutdown. Drive `Minter → securely connected → loss → relistening`, press `[l]`, and prove the exact cached link is recopied only after the prior copy job is cancelled and reaped. Pin every status string.

**Files** — Create: `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_relistening_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_redialling_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_unreachable_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_rejected_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_timed_out_layout.snap`, `src/ui/snapshots/resonance__ui__layout__tests__wide_direct_room_full_layout.snap`. Modify: `src/net/direct/session.rs`, `src/net/direct/runtime.rs`, `src/app.rs`, `src/ui/layout.rs`, `src/ui/participants.rs`.

**Verification** — `cargo test net::direct::session && cargo test net::direct::runtime && cargo test ui::participants` — role recovery and all user-visible statuses pass under controlled and real time.

### Task 9: Remove the raw address-based frontend

**Changes** — Remove `--port`, `--peer`, `--seat`, the raw headless launch and lifecycle, and the raw process suite. Keep secure headless mint/join and offline render grammar.

**Tests** (`src/cli.rs`, unit; `tests/cli.rs`, binary; `tests/direct_link_e2e.rs`, process) — Red first on the final usage and mode matrix. Retain secure argument conflicts, setup exit codes, offline rendering, and release direct-link process coverage.

**Files** — Delete: `tests/headless_e2e.rs`. Modify: `src/cli.rs`, `src/main.rs`, `src/headless/mod.rs`, `tests/cli.rs`.

**Verification** — `cargo test --bin resonance && cargo test --test cli && cargo test --release --test direct_link_e2e -- --test-threads=1` — no supported raw frontend remains and secure headless remains green.

### Task 10: Delete plaintext transport and close active documentation

**Changes** — Delete raw protocol, session, worker, raw-only tuning, exports, imports, and fixtures. Update active testing, decisions, and TODO documentation for secure direct links and retired interactive playback. Retain dated specs and research as historical records.

**Tests** (`src/net/direct/**`, secure unit/integration; `src/net/peer_audio.rs`, unit; final source audit) — Red first by running the retirement audit before deletion. Preserve every secure transport, shared media, offline render, UI, and process test.

**Files** — Delete: `src/net/protocol.rs`, `src/net/session.rs`, `src/net/thread.rs`, and any remaining snapshot with the retired `wide_network_` prefix. Modify: `src/net/mod.rs`, `src/tuning.rs`, `docs/testing.md`, `docs/decisions.md`, `TODO.md`, and any residual source or tests named by the audit. Direct-link UI snapshots use the `wide_direct_` prefix.

**Verification** — Run the complete automated gate and retirement audit from Overall validation — the release tree has no plaintext transport or interactive playback surface.
