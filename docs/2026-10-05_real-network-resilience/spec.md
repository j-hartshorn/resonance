# Spec: Real-network resilience for the direct pair link

> **Paused after Task 7.** Tasks 1-4, 6, and 7 are delivered; Task 5 is not started. `docs/2026-12-23_internet-joining/spec.md` takes over Tasks 11, 12, and 14 and reverses the decision against Docker fault tests. The remaining tasks wait for evidence from real calls.

## Context

The secure direct pair link (`docs/2026-07-24_secure-direct-link-webrtc/spec.md`) is verified over loopback and one Docker bridge (`docs/testing.md`). The first real two-Mac test over Tailscale failed on both sides: signalling completed over TCP, then each worker died on its first ICE check because macOS returns `EADDRNOTAVAIL` when the advertised `127.0.0.1` candidate is paired with an off-host address. That one errno was fixed in `dbc868c`, and the call now connects.

A follow-up review of the networking code found the same class of fault elsewhere: behaviour that the loopback and bridge topologies cannot produce, but that ordinary home networks, Wi-Fi, VPNs, and laptops produce routinely. A single transient send error still ends a call permanently, the session never recovers from a dead worker and misreports it as "Rejected", interface addresses are read once at startup, candidate ordering and truncation follow numeric address order, the TUI blocks while joining, and a quick rejoin after peer loss is refused as "Room is full".

Group voice (`docs/2026-08-17_secure-group-voice/spec.md`) will replace the pair session and admission policy, but keeps the runtime socket machinery. This change hardens today's pair path so real-network testing can continue before and alongside group work; the runtime-level fixes carry forward.

Diagnosing the first failure needed a hand-written capture script on both machines, and even then the root cause (an errno) was inferred rather than observed: the TUI writes no log, and the headless event stream records lifecycle milestones but no addresses, attempts, or errors. Real-network testing needs every session to leave a self-explanatory record without special setup.

## Goals

- A live call survives transient UDP send errors and receive route errors (Wi-Fi drop or roam, undocking, VPN reconnect, full output queue) and only fails through ICE consent or DTLS timers. Any other receive error ends only the current attempt, not the worker.
- A worker that dies anyway fails visibly and honestly: no indefinite redial, no false "Rejected", and joiners of a dead minter see it as unreachable.
- Each mint and join uses the machine's current interface addresses, so starting the app before Wi-Fi or Tailscale, or changing networks, does not leave it on stale addresses.
- Candidate ordering favours the default-route LAN address, never advertises loopback alongside a usable address, and keeps every pair between two updated peers within str0m's candidate-pair cap.
- The TUI stays responsive (renders, accepts input, quits) while a join or redial is in flight.
- A joiner that rejoins shortly after losing its peer is admitted once the minter releases the seat, instead of stopping at "Room is full".
- Every TUI call session and direct headless session writes a JSON-lines session log to the working directory by default, detailed enough to reconstruct addresses, signalling, ICE progress, the selected path, every failure with its OS errno, recovery decisions, and status changes, without any secret.

## Non-goals

- Changing ICE consent timing: the ~22 s str0m default stays (agreed).
- Automatic worker restart or supervision (agreed: visible failure instead).
- NAT traversal, peer-reflexive candidates from unadvertised sources, STUN/TURN, IPv6.
- Mid-call address changes: no ICE restart or trickle; a call whose selected path disappears ends through consent or an attempt-level receive error and then recovers through the existing TUI redial.
- Signalling accept-loop errors, pre-authentication admission hardening, and Hello replay (reviewed as #8 and #9); group voice redesigns admission.
- Automated degraded-network or Docker fault scenarios (agreed: in-process fault injection plus a manual two-host checklist).
- Changes to the link format, SDP profile, codec, or playout.
- str0m's internal `tracing` output, log rotation or retention, an opt-out flag, or any upload of telemetry. Offline render mode writes no session log.

## Key discoveries

### Send and receive errors

- Only STUN and teardown sends tolerate candidate errors; any other send error, and any non-route receive error, becomes `WorkerErrorCategory::Io` (`src/net/direct/runtime.rs:3176`, `src/net/direct/runtime.rs:3199`, `src/net/direct/runtime.rs:1994`). The classification test pins that behaviour (`src/net/direct/runtime.rs:5730`).
- `apply_attempt_result` turns `Io` into worker exit and every other category into an attempt-level failure (`src/net/direct/runtime.rs:2029`). Engine, protocol, routing, and timeout failures therefore already recover; socket I/O is the exception.
- macOS returns `EHOSTUNREACH` on every send to an on-link host that stops answering ARP, and `EADDRNOTAVAIL` from a socket whose address has gone (probed locally; `dbc868c`). ENOBUFS on a full Wi-Fi queue and EPERM/EACCES from packet filters are from memory, not probed.
- str0m tolerates silent paths: consent fails only after its STUN retransmit schedule is exhausted, about 22 s with the defaults (`is-0.10.0/src/stun.rs:64`, `DEFAULT_MAX_RETRANSMITS = 9`).

### Worker death

- `DirectSession` starts one worker at construction and never replaces it (`src/net/direct/session.rs:381`).
- With the worker dead, the minter's signalling thread keeps accepting, and its offer handler answers an authenticated `Reject(LocalSetup)` because the worker command channel is closed (`src/net/direct/runtime.rs:956`). The joiner treats that as terminal "Rejected" (`src/net/direct/session.rs:333`), while its own dead worker maps to `Setup` and redials every ≤5 s for ever (`src/net/direct/session.rs:348`).

### Addresses and candidates

- Addresses are discovered once per process (`src/call.rs:100`, `src/main.rs:129`), stored in the worker as `bind_addresses`, and re-bound on each activation (`src/net/direct/runtime.rs:458`, `src/net/direct/runtime.rs:491`). Addresses that no longer exist fail to bind and are silently dropped (`src/net/direct/runtime.rs:3118`, `src/net/direct/runtime.rs:3135`), so a stale set can leave only `127.0.0.1`.
- The minter returns its cached link on every later mint (`src/net/direct/session.rs:405`).
- Discovery and binding sort addresses ascending and truncate to 16 (`src/net/direct/runtime.rs:1283`, `src/net/direct/runtime.rs:3091`). Socket order becomes candidate order, and str0m's host local preference falls with each added candidate (`is-0.10.0/src/preference.rs:77`). Numeric order puts `10.x`, `100.64/10` (Tailscale), and `127.0.0.1` ahead of the usual `192.168.x` LAN.
- str0m prunes to the 100 highest-priority candidate pairs (`is-0.10.0/src/agent.rs:918`) and does not expose that limit through `RtcConfig`. Sixteen addresses on each side is 256 pairs.
- A connected-but-unsent UDP socket reports the source address the kernel would use for the default route; on this Mac it returned the `en0` LAN address rather than the Docker and VM bridges. No packet is sent.
- The link format requires sorted endpoints (`src/net/direct/capability.rs:89`), so ranking can change candidate order but not link bytes.

### Joining and admission

- Each join and redial runs the TCP bootstrap on a spawned thread and then blocks on `join()` (`src/net/direct/runtime.rs:1407`). `DirectSession::status()` performs redials (`src/net/direct/session.rs:498`) and the TUI calls it on every refresh (`src/app.rs:647`), so the UI thread blocks for up to the 3 s connect plus the answer wait.
- `Full` is terminal for the joiner (`src/net/direct/session.rs:332`). After an unclean loss, the minter keeps the seat occupied until its own consent failure, so a joiner that restarts and rejoins within ~22 s stops at "Room is full".

### Logging today

- The only event writer is headless and opt-in through `--events FILE` (`src/headless/events.rs:4`, `src/cli.rs:70`); it records lifecycle milestones and per-second counters, but no addresses, attempts, or errors. The TUI writes nothing.
- Worker errors carry only a category and a static message, so the OS errno is lost at the point of failure (`src/net/direct/runtime.rs:80`).
- The joiner's parallel endpoint attempts collapse into one preferred error (`src/net/direct/bootstrap.rs:932`, `src/net/direct/bootstrap.rs:1293`), so which endpoints were refused, timed out, or answered is not recorded.
- The TUI session drains worker events and discards them (`src/net/direct/session.rs:212`).
- str0m and `is` log ICE credentials (`ufrag`/`pwd`) at debug level in plain text unless their `pii` feature is on (`is-0.10.0/src/agent.rs:416`, `is-0.10.0/src/agent.rs:529`, `str0m-0.21.0/Cargo.toml:69`), and that feature also redacts every address.
- Process E2E tests already assert that capability fragments never appear in stdout, stderr, or events (`tests/direct_link_e2e.rs:33`), and pass `--events` explicitly (`tests/direct_link_e2e.rs:324`).

## Proposed approach

### Datagram errors are packet loss, not worker failure

A failed UDP send is a dropped datagram in every phase and for every packet type: STUN, DTLS, SCTP, SRTP, and teardown. It is counted and the worker carries on. A path that keeps failing is ended by the mechanisms built for that: ICE consent during a call, and the existing readiness deadline during setup. The send-side errno classification is deleted rather than widened, because no send errno is evidence that the attempt, rather than one path, is broken.

Receive keeps ignoring route errors. Any other receive error fails only the current attempt, through the existing attempt-level failure path, instead of exiting the worker, and the failed attempt's whole UDP socket set is retired so nothing busy-loops. A joiner's next redial binds fresh sockets anyway. Before its next attempt, a minter binds a fresh UDP set on the same addresses, omitting any that no longer bind; its TCP listeners and link are unchanged because the link carries only TCP endpoints. Other attempt failures keep reusing sockets as today. Socket I/O therefore joins engine, protocol, routing, and timeout errors as attempt-level failures, and the worker exits only through shutdown, panic, or another internal bug.

The headless `stats` event gains a monotonic `send_failures` counter, so a two-host run can show that sends failed and the call continued.

### Dead worker fails visibly

When the worker has exited, the session reports a new terminal `NetworkStopped` status, which the TUI shows as "Networking stopped. Restart Resonance." Mint and join are disabled and no redial runs. A minter whose worker has died stops its signalling listener within one status refresh, so a joiner gets connection refused, sees "Unreachable", and keeps its ordinary redial. Headless mode keeps exiting `1` with the worker error.

A joiner whose bootstrap succeeded but whose ICE connectivity then failed shows "Unreachable" rather than "Rejected", and recovery treats it like any other unreachable result. The remaining mappings are unchanged: readiness expiry stays "Timed out"; DTLS, fingerprint, protocol, and control validation failures, authenticated rejects, and invalid links stay "Rejected".

### Addresses are discovered per activation

Startup no longer discovers addresses. Each mint, join, and redial discovers the current set and binds exactly that set. A failure to discover or bind fails only that activation.

A second mint while the minter is listening rediscovers. If the ranked set equals the set its link was minted from, it returns the cached link unchanged; otherwise it retires the old listener and mints a fresh link, which the TUI shows and copies as usual. Relistening after a lost peer keeps the existing link, preserving the current stable-link contract.

### Ranked, bounded candidates

Discovery returns at most 10 addresses in this order:

1. the default-route source address, found by connecting an unsent UDP socket to a documentation address;
2. other RFC 1918 private addresses;
3. every other usable non-loopback address, including public and `100.64.0.0/10` shared addresses (Tailscale and carrier-grade NAT);
4. `127.0.0.1`, only when nothing else remains.

Ties within a class sort ascending so the order is deterministic. Binding preserves that order, so the first address becomes the highest-priority local candidate. Ten addresses on each side is at most 100 pairs, which str0m keeps without pruning when both peers run this change. The local discovery cap is separate from the remote limit: links and SDP still accept up to 16 remote endpoints and candidates, so an older peer can still connect, with str0m pruning beyond 100 pairs as today. The link still encodes endpoints in canonical sorted order.

Placing Tailscale after the default-route and RFC 1918 addresses means two machines on the same LAN connect directly rather than through WireGuard, while machines on different LANs still reach the Tailscale pair once the LAN pairs fail.

### Non-blocking join and redial

Initial join and every redial run their TCP bootstrap off the caller's thread. The session returns its current status immediately ("Connecting" or "Redialling") and applies the outcome on a later status refresh. A newer join, a role change, or shutdown supersedes an in-flight attempt, and its late result is discarded. The TUI keeps rendering and accepting input, and quitting during a join completes within the existing shutdown bound. Headless join keeps its current blocking start because it has no UI loop.

### Room-full is retried briefly

A `Full` response is retried with the existing backoff unless it arrives 30 s or more after the first `Full` of that join, in which case the joiner stops at "Room is full (2/2)". The window is checked only when a `Full` arrives, so the final verdict can land a backoff interval after 30 s. Other retryable results (`Busy`, unreachable, timed out) keep retrying under their existing rules without resetting the window; success or a new join target resets it. During the window the status is "Redialling". Thirty seconds covers the minter's ~22 s consent timeout plus margin, so a joiner that restarts after an unclean loss is admitted once the minter releases the seat. A genuinely full room is reported after the window instead of immediately.

### Session log by default

Every TUI call session and every direct headless session writes one JSON-lines session log. By default it goes to `./resonance-<unix-seconds>-<pid>.jsonl` in the working directory, created owner-only (`0600`) like the capability file. In headless mode `--events FILE` keeps working and chooses the path instead. The default log is best-effort: if it cannot be created, or a later write or flush fails, the session stops logging, says so once (a TUI message, or one stderr line in headless), and the call continues. An explicit `--events FILE` is a requested output like `--sink`, so its creation, write, and flush failures stay fatal as today. Offline render mode writes no log. The repository and the Docker build context ignore `resonance-*.jsonl`.

The session log is the existing event stream, extended. Existing event families keep their names and fields; new families are added; every line stays one flat JSON object with `event` first and integer `t` milliseconds since process start. It carries enough to reconstruct a session from the file alone:

- **Session:** start with wall-clock time, crate version, git commit when available, OS, and mode (`tui` or `headless`).
- **Addresses:** each discovery's ranked list and the default-route address, and each bind result with any address omitted and its errno.
- **Link and bootstrap:** link minted with its endpoint addresses; a join started with the target endpoints; each endpoint's TCP outcome as it happens (connected, refused, timed out, or another error with errno); endpoints still in flight when another endpoint wins are not awaited, so logging never delays a join; the bootstrap result names the winning endpoint, or carries the reject reason or busy/full, and an endpoint without an outcome line was cancelled.
- **ICE and DTLS:** local and remote candidate addresses for each attempt, ICE state changes, DTLS connected, secure readiness, and every change of the path carrying DTLS and media (local and remote address of non-STUN sends), including mid-call failover. str0m keeps its nomination events internal and samples the pair only once a second, so the worker observes path changes from its own outgoing non-STUN transmits instead.
- **Datagram errors:** within each attempt, the first send error for each distinct (errno, local, remote) and the first receive error, including ignored route errors, for each distinct (errno, local); a failed receive has no reliable remote address, so none is recorded. The de-duplication state resets with each attempt. Per-second totals appear in `stats` as `send_failures` and `receive_errors`.
- **Link quality:** while an attempt has an engine, each `stats` line also carries `rtt_ms`, `ingress_loss`, `egress_loss`, cumulative RTP payload counters `bytes_rx` and `bytes_tx`, and cumulative `rtp_gaps`, taken from str0m's per-second `PeerStats` and the engine's existing gap counter. Rates are derived from successive lines. Network loss can then be told apart from local underruns.
- **Failures and recovery:** every attempt failure with category and errno when one exists, each scheduled retry with its delay and reason, the room-full window, worker exit, and each session status transition (`Listening`, `Connecting`, `Redialling`, `Unreachable`, `NetworkStopped`, and so on).

The log never contains the capability URI or its secret, SDP, ICE credentials, DTLS keying material, or audio. Addresses, ports, and errnos are recorded; peers already see each other's addresses by design (`docs/decisions.md`, decision 4). Candidates are logged as addresses only, never through formats that include ICE fields. Datagram errors are rate-limited as above so an outage writes a bounded number of lines.

Diagnostics cross from the worker to the frontend through a bounded, non-blocking queue. When it is full, further diagnostics are dropped and counted, and the next drain writes one `log_dropped` record with the count, so loss is visible rather than silent. Diagnostics from setup, failed activation, and shutdown are not lost at those boundaries: a failed mint or join still yields its records to the frontend, and shutdown returns the worker's final diagnostics alongside its outcome, including on error, so the frontend writes them before the final flush.

### Manual two-host checklist

`docs/testing.md` gains a short two-host checklist for real-network faults. Headless mode is one-session and exits on peer loss, so recovery and status checks use the TUI; packet-loss checks use `scripts/direct_link_diag.sh`, whose generated source becomes long enough (about two minutes) to cover a fault mid-call.

- Headless, Wi-Fi off and back on within about 3 s mid-call: either the call continues and stats show `send_failures` above zero, or, if the socket does not survive address removal (see Risks), it ends through consent or an attempt-level receive error. Either outcome is recorded with its error.
- TUI, `tailscale down` then `up` within about 3 s mid-call over Tailscale: the call continues, or ends through consent or an attempt-level receive error and then redials.
- TUI, app started before Wi-Fi or Tailscale is up, network then connected, then mint or join: the link carries the new addresses and the call connects.
- TUI, joiner killed and restarted within 10 s: it shows "Redialling", then connects within about 30 s.
- TUI, join to a peer that is offline: the TUI stays responsive and quits promptly.

## Key decisions & tradeoffs

- **Scope is the pair path, #1–#6 of the review** (agreed). Session and admission fixes will be replaced by group voice; they are accepted as short-lived so real-network testing can continue now. Runtime socket, discovery, and ranking changes carry forward.
- **Treat every UDP send failure as loss** (agreed via review fix). Rejected: extending the errno allowlist, because each new network or OS has produced another errno, and str0m's own timers already end dead paths.
- **Visible failure on worker death, no auto-restart** (agreed). Rejected: a supervisor that restarts the worker and re-mints, because worker death should now only follow internal bugs.
- **Keep the ~22 s consent timeout** (agreed). Rejected for now: tightening str0m STUN timing to ~10 s or ~5 s.
- **Retry `Full` for 30 s rather than releasing the seat sooner** (agreed with the consent decision). Cost: a genuinely full room is reported after 30 s rather than immediately.
- **Verification by in-process fault injection plus a manual two-host checklist** (agreed). Rejected: a Docker link-cut scenario, which proves Linux errnos only and needs `NET_ADMIN`; group voice Phase 3 can add it.
- **Re-mint only when the address set has changed** (proposal, kept after simplification review). Keeps the existing stable-link contract for repeated mints, and avoids handing out a dead link when addresses changed. Rejected: always minting fresh, which would revoke shared links without cause. The comparison stays inside the runtime.
- **Rank by default route, then RFC 1918, then everything else; cap at 10** (agreed). Rejected: a separate public-above-Tailscale class, which no evidence showed was needed; interface-name heuristics (`en*`, `bridge*`, `utun*`), which are OS-specific and brittle, and raising str0m's pair cap, which `RtcConfig` does not expose.
- **Show ICE disconnection before readiness as "Unreachable"** (agreed; deferral considered and rejected because blocked-UDP failures are the next likely real-network confusion). A failed media path is not a rejection; DTLS and validation failures stay "Rejected". The first Tailscale test's "Rejected" came from worker death, which `NetworkStopped` now covers.
- **Session log on by default, written by Resonance itself** (agreed). Every call session leaves a record in the working directory with no setup. Rejected: str0m's `tracing` output, which prints ICE credentials unless `pii` is on and then hides every address; it can be added behind an opt-in later if this log proves insufficient. Default-on is for the testing period; revisit before wider use.
- **One extended event stream, not a second log format** (proposal). The session log is a superset of today's headless events, and `--events` chooses its path. Rejected: a separate diagnostic file beside `--events`, which would duplicate writers and timelines.
- **Per-attempt de-duplication by (errno, local, remote)** (agreed). Rejected: one example error per attempt, which hides concurrent failing paths on multi-interface hosts.
- **Per-second link quality from str0m `PeerStats`** (agreed). Enabling str0m's 1 s stats interval adds RTT, loss, and byte counters without new crates. Rejected: deferring quality telemetry, which would leave choppy-audio reports undiagnosable.
- **Cancelled join endpoints are implicit** (agreed). The bootstrap result names the winning endpoint; any endpoint without an outcome line was cancelled when the winner answered. A one-line code comment at the result log states this. Rejected: explicit `superseded` records, which add cancellation bookkeeping for little extra evidence.
- **Unix-seconds file names** (proposal). Sortable and needs no date formatting code; the wall-clock time is inside the first line.

## Risks / unknowns

- Whether a macOS UDP socket bound to an address keeps working after the address is removed and re-added (Wi-Fi off/on with the same DHCP lease). Expected yes; the checklist settles it. If not, a Wi-Fi blip ends the call through consent or an attempt-level receive error, and the TUI redial recovers it.
- Treating every send error as loss could hide a persistently broken socket for up to the consent timeout. Bounded by consent and readiness timers; the `send_failures` counter makes it visible.
- The default-route probe returns nothing on hosts without a default route; ranking then falls back to address class alone.
- Dropping loopback when another address exists means same-host runs use the LAN address. Same-host sends to a local address still route via `lo0`, but a host firewall that filters its own LAN address would break local testing.
- Non-blocking join adds concurrency to the session. Stale results must not overwrite a newer attempt; this needs deterministic tests with a controllable bootstrap.
- macOS errnos beyond the probed `EHOSTUNREACH` and `EADDRNOTAVAIL` (ENOBUFS, EPERM) are from memory. The send-side change does not depend on knowing them.
- Session logs accumulate in whatever directory Resonance is started from, and contain peer IP addresses. Owner-only mode and the gitignore entry limit accidental exposure; there is no rotation.
- New event families interleave with existing ones. Tests that assert adjacency (`seat_assigned` immediately before `peer_connected`) must keep holding, or be restated as ordering over the existing families only.
- Logging on the worker's hot path must not block audio. Writes happen on the frontend side from drained events, and datagram errors are rate-limited.

## Dependencies

- Current pair transport: `docs/2026-07-24_secure-direct-link-webrtc/spec.md`.
- Future replacement of session and admission: `docs/2026-08-17_secure-group-voice/spec.md`.
- Test layers and the manual diagnostic: `docs/testing.md`, `scripts/direct_link_diag.sh`.
- `str0m` 0.21 and `is` 0.10 ICE behaviour (consent, pair cap, candidate preference), verified against `~/.cargo/registry` source.
- No new crates.

## Plan

### Acceptance criteria

- A secure call keeps `SecureReady` and keeps delivering audio after injected UDP send failures of any errno and in any phase, and the failures are counted in session-log `stats` as `send_failures`, with the first failure per (errno, local, remote) logged.
- A non-route receive error fails only the current attempt; the worker thread keeps running, does not busy-loop on a socket that keeps failing, and the next attempt in either role uses a working socket, with the minter's link unchanged.
- After the worker exits, the session reports `NetworkStopped`, performs no redial, disables mint and join, and a joiner dialling that minter's link gets "Unreachable" rather than an authenticated reject.
- ICE disconnection before readiness reports "Unreachable"; readiness expiry still reports "Timed out"; DTLS and validation failures, authenticated rejects, and invalid links still report "Rejected".
- Discovery returns at most 10 addresses in the ranked order of the Proposed approach, with loopback only when nothing else remains, and the first bound address yields the highest-priority local candidate. Links and SDP with 16 remote endpoints or candidates are still accepted.
- Each mint, join, and redial binds the addresses current at that moment; a second mint returns the identical link when the ranked set is unchanged and a fresh link when it changed.
- `DirectSession::join` and `DirectSession::status` return without waiting for the TCP bootstrap; a superseded attempt's result never changes the current status.
- A joiner receiving `Full` shows "Redialling" and retries until a `Full` arrives 30 s or more after the first; it connects if the seat frees first, and otherwise stops at "Room is full (2/2)".
- With no flags, a TUI call session and a direct headless session each write `./resonance-<unix-seconds>-<pid>.jsonl` (`0600`); `--events FILE` redirects the headless log; an unwritable directory produces one warning and the session continues; render mode writes nothing.
- From a session log alone, a reader can see per-second RTT, loss, cumulative byte counters, and RTP gaps during a call, every change of the media path, the discovered addresses, link and bootstrap endpoint outcomes, candidates, ICE progress, each failure with its category and errno, each retry with its reason, and each status transition.
- No session log contains a capability URI or secret fragment, SDP, or ICE credentials.
- `just verify` passes.

### Overall validation

- `just verify` — formatting, lint, all tests, and the release direct-link E2E pass; the `str0m` feature audit still shows `aws-lc-rs`.
- `just verify-topology` — the isolated Docker topology still passes with ranked discovery.
- Feedback checkpoint: run the manual two-host checklist from `docs/testing.md` with a second Mac over Tailscale and over a shared LAN. It resolves the socket-rebind risk and confirms the user-visible states.

### Planning context

- `just lint` currently fails on `main` with 11 Clippy 0.1.98 errors unrelated to this change (`chunks_exact` with constant size, one `unnecessary_unwrap`); `just verify` cannot pass until they are fixed.
- The runtime `Trace` seam already injects one teardown close-notify send error (`src/net/direct/runtime.rs:3271`, `fail_next_teardown_close_notify`) and a fatal I/O command (`Command::TriggerFatalIo`, `src/net/direct/runtime.rs:2132`). Fault-injection tests extend these rather than adding product flags.
- Session tests use a fake `WorkerPort` and a controllable `RecoveryContext` clock (`src/net/direct/session.rs:140`, `src/net/direct/session.rs:229`, `fake_session_with_recovery`). The existing `recovery_retries_unreachable_and_timeout_then_stops_on_connected_full` test (`src/net/direct/session.rs:1308`) pins `Full` as terminal and changes in Task 13.
- `worker_error()` reports both attempt failures and worker exit (`src/net/direct/runtime.rs:3009`); worker exit is only observable through the thread handle, currently test-only (`src/net/direct/runtime.rs:890`).
- ICE `Disconnected` before close maps to `engine::Error::Control` (`src/net/direct/engine.rs:447`), which is why a failed path reads as "Rejected".
- Startup discovery is a step of `call::compose` (`src/call.rs:50`, `src/call.rs:100`) and of headless start (`src/main.rs:129`); its compose tests change in Task 12. Headless direct tests inject explicit loopback `local_addresses` (`src/headless/direct.rs:862`, `src/headless/direct.rs:888`, `src/headless/direct.rs:1236`), and session tests assert loopback identity (`src/net/direct/session.rs:1683`).
- The minter keeps its UDP sockets across attempts: failed commands retire to dormant without rebinding (`src/net/direct/runtime.rs:2400`, `src/net/direct/runtime.rs:2916`). The link carries only TCP listener endpoints (`src/net/direct/runtime.rs:463`).
- `MAX_ADDRESSES = 16` governs both local binding and the remote candidate set (`src/net/direct/runtime.rs:48`, `src/net/direct/runtime.rs:3095`, `src/net/direct/runtime.rs:3164`); SDP has its own `MAX_CANDIDATES = 16` (`src/net/direct/sdp.rs:15`).
- The joiner bootstrap helper applies the answer and retires the role on failure (`src/net/direct/runtime.rs:515`, `src/net/direct/runtime.rs:1407`), and answer commands bind the attempt ID when submitted (`src/net/direct/runtime.rs:828`). Moving it off-thread must not let an old result touch a newer attempt.
- Headless `stats` is a byte-exact JSON line (`src/headless/events.rs:54`, test at `src/headless/events.rs:222`); `tests/direct_link_e2e.rs:685` parses it. The E2E also requires `link_minted` to be the first event with no fields (`tests/direct_link_e2e.rs:715`) and `seat_assigned` immediately before `peer_connected` (`tests/direct_link_e2e.rs:720`); both are restated in Task 2, as is the requirement that pre-readiness failures leave an empty event file (`tests/direct_link_e2e.rs:337`).
- `tests/cli.rs:245` runs a direct headless session without `--events` in the inherited working directory, and the isolated Docker image copies the whole build context (`tests/isolated_direct_link/Dockerfile:7`); `.dockerignore` does not yet exclude session logs.
- The worker event ring holds 64 records and silently drops on overflow (`src/net/direct/runtime.rs:46`); failed activation retires the role and its queued events (`src/net/direct/runtime.rs:515`), and headless finish flushes before shutting the worker down (`src/headless/direct.rs:358`).
- Explicit `--events` write and flush failures end the headless session today, pinned by `event_flush_failure_removes_publication_and_closes_listener` (`src/headless/direct.rs:1079`).
- Headless opens its writer only for `--events` (`src/main.rs:117`). The TUI path enters through `Launch::Call` (`src/main.rs:40`) and `app::run` (`src/app.rs:883`), and polls the session in `refresh_direct` (`src/app.rs:647`), which is where drained session events reach a TUI writer.
- Conventions: unit tests live beside the code in `#[cfg(test)] mod tests`; Rust style follows `docs/rust-api-style-guide.md`; commits are signed off; no new crates.

### Tasks

#### Task 1: Restore a clean lint gate

**Changes** — `just lint` passes on current `main` with no behaviour change.
**Tests** — None new; the existing suite proves behaviour is unchanged.
**Files** — Modify: the files Clippy reports (`src/` and `tests/`).
**Verification** — `just lint` exits 0; `just test` passes.

#### Task 2: Write a session log by default

**Changes** — TUI call sessions and direct headless sessions open the session log at `./resonance-<unix-seconds>-<pid>.jsonl` (mode `0600`), or at `--events FILE` in headless mode. The first line is the session-start event. The TUI writes the existing lifecycle families (`link_minted`, `seat_assigned`, `peer_connected`, `peer_lost`, `peer_muted`, `stats`) that headless already writes, which gives the TUI session port access to the same counters, plus each session status transition. The default log is best-effort (creation, write, or flush failure warns once and the call continues); an explicit `--events` keeps today's fatal behaviour. Render mode writes nothing. `.gitignore` and `.dockerignore` ignore `resonance-*.jsonl`. Writes happen on the frontend thread from drained events, never inside the worker.
**Tests** — Red first (`src/headless/events.rs`): byte-exact lines for the session-start and status-transition events. The frontend module that opens the log: default path in a temporary working directory, `0600` mode, `--events` override, and a failing writer that disables the default log with one warning while the session continues; `event_flush_failure_removes_publication_and_closes_listener` (`src/headless/direct.rs`) still holds for explicit `--events`. `src/app.rs`: a TUI session with a fake session port records a status transition, `peer_connected`, and `stats` through an in-memory writer. `tests/direct_link_e2e.rs`: the first-event, adjacency, and empty-on-failure assertions (`tests/direct_link_e2e.rs:337`) are restated so pre-readiness failures may contain diagnostics but still no `seat_assigned`, `peer_connected`, or non-silent output. `tests/cli.rs`: every child process runs in a temporary working directory; render mode leaves no `resonance-*.jsonl`, and a failing direct headless run without `--events` leaves its log there, not in the repository.
**Files** — Modify: `src/headless/events.rs`, `src/headless/direct.rs`, `src/main.rs`, `src/app.rs`, `src/net/direct/session.rs`, `tests/direct_link_e2e.rs`, `tests/cli.rs`, `.gitignore`, `.dockerignore`.
**Verification** — `just test` and `just test-direct` pass; `find . -name 'resonance-*.jsonl' -not -path './target/*'` finds nothing after the test run; running `just run`, quitting, and opening the new `resonance-*.jsonl` shows the session-start line.

#### Task 3: Log addresses, links, and bootstrap outcomes

**Changes** — The session log records each discovery's addresses, bind omissions with errno, link endpoints, join target endpoints, each endpoint's TCP outcome as it happens with errno, and the bootstrap result naming the winning endpoint or carrying the reject reason or busy/full. Endpoints still in flight when a winner answers are cancelled without an outcome line; a one-line comment at the result log says so. Diagnostics produced during a failed mint or join reach the frontend, including headless setup before its event loop.
**Tests** — Red first (`src/net/direct/bootstrap.rs`): a joiner against one refused endpoint, one silent endpoint, and one answering endpoint records the refusal and a result naming the answering endpoint, writes no outcome for the silent endpoint, and completes without waiting for its timeout. `src/net/direct/runtime.rs`: a join whose every endpoint is refused returns its endpoint outcomes with the error, and a mint whose binding fails returns its discovery and bind diagnostics with the error. Headless setup (`src/main.rs`) writes those records to the log before exiting on a failed mint or join. `src/headless/events.rs`: byte-exact lines for each new family. `tests/direct_link_e2e.rs`: a clean loopback call's log contains discovery, link endpoints, endpoint outcomes, and the bootstrap result; the wrong-secret and stale-link failure scenarios' logs contain their endpoint outcomes and results.
**Files** — Modify: `src/net/direct/bootstrap.rs`, `src/net/direct/runtime.rs`, `src/net/direct/session.rs`, `src/headless/events.rs`, `src/headless/direct.rs`, `src/main.rs`, `src/app.rs`, `tests/direct_link_e2e.rs`.
**Verification** — `just test` and `just test-direct` pass.

#### Task 4: Log ICE progress, receive errors, and failures

**Changes** — The session log records local and remote candidate addresses per attempt, ICE state changes, DTLS connected, secure readiness, the first receive error per (errno, local) within the attempt, including ignored route errors, with no remote address, per-second `receive_errors` in `stats`, every attempt failure with category and errno, and worker exit. Worker errors carry the OS errno where one exists. Worker diagnostics cross a bounded non-blocking queue whose drops are counted and reported once per drain as `log_dropped`. Shutdown returns the worker's final diagnostics alongside its outcome, including on error, and the frontend writes them before its final flush. Candidates are logged as addresses only. The TUI's lifecycle lines (`seat_assigned`, `peer_connected`, `peer_lost`, `peer_muted`) come from the drained worker events rather than from status snapshots, so readiness and loss between two frames are not lost (Task 2 derives them from status snapshots).
**Tests** — Red first (`src/net/direct/runtime.rs`, in-process): a loopback pair's drained diagnostics include candidates, ICE state changes, and secure readiness in order; an injected failure carries its category and errno; saturating the queue yields one `log_dropped` with the exact count and never blocks the worker; shutdown returns the worker's final diagnostics, including on error. Injected route and non-route receive errors produce one first-error record per (errno, local) and count every repeat in `receive_errors`, and the same receive error in a later attempt produces a fresh record; `src/headless/direct.rs` and `src/app.rs` show a non-zero `receive_errors` in emitted stats. `src/app.rs`: readiness and closure in one drained batch still write `seat_assigned`, `peer_connected`, and `peer_lost`. Frontend shutdown tests in both `src/headless/direct.rs` and `src/app.rs` show the worker's final diagnostics written before the final flush, on both success and error returns. A controlled negotiation retains the actual offer and answer ICE `ufrag`/`pwd` and DTLS fingerprints and asserts none appear in the serialised log, while candidate addresses do. `src/headless/events.rs`: byte-exact lines for each new family and the `receive_errors` stats field. `tests/direct_link_e2e.rs`: a clean loopback call's log contains candidates and ICE progress, and the redaction assertions cover the whole session log.
**Files** — Modify: `src/net/direct/runtime.rs`, `src/net/direct/engine.rs`, `src/net/direct/session.rs`, `src/headless/events.rs`, `src/headless/direct.rs`, `src/main.rs`, `src/app.rs`, `tests/direct_link_e2e.rs`.
**Verification** — `just test` and `just test-direct` pass; a TUI loopback call on one machine (`just run` twice, `l` then `j`) produces logs showing endpoint outcomes, candidates, and ICE progress.

#### Task 5: Log per-second link quality and path changes

**Changes** — str0m's stats interval is set to 1 s. Each `stats` line carries `rtt_ms`, `ingress_loss`, `egress_loss`, cumulative `bytes_rx` and `bytes_tx`, and cumulative `rtp_gaps` while an attempt has an engine (absent values are written as `null`). The worker logs every change of the (local, remote) address pair carrying its non-STUN sends, observed from its own transmits.
**Tests** — Red first (`src/net/direct/engine.rs`): feeding a `PeerStats` event updates the reported quality values. `src/net/direct/runtime.rs`: non-STUN transmits on pair A, then B, then A again within one second produce three path-change records in order; repeated sends on one pair produce none; STUN transmits never produce one. `src/net/direct/sdp.rs`: `rtc_configuration_pins_crypto_reordering_and_opus` also pins the 1 s stats interval. `src/headless/events.rs`: byte-exact `stats` lines with and without quality values. `tests/direct_link_e2e.rs`: a clean loopback call's `stats` lines carry non-null `rtt_ms` and non-decreasing, eventually growing `bytes_rx` after `peer_connected`, and its log has at least one path-change record.
**Files** — Modify: `src/net/direct/sdp.rs`, `src/net/direct/engine.rs`, `src/net/direct/runtime.rs`, `src/headless/events.rs`, `src/headless/direct.rs`, `src/app.rs`, `tests/direct_link_e2e.rs`.
**Verification** — `just test` and `just test-direct` pass.

#### Task 6: Treat UDP send failures as packet loss

**Changes** — Every failed or short UDP send, in active and teardown phases and for every packet type, is dropped and counted by the worker; no send result exits the worker or fails the attempt. The first failure for each distinct (errno, local, remote) within the attempt is logged with its addresses; repeats only count.
**Tests** (`src/net/direct/runtime.rs`, unit and in-process) — Red first: a secure in-process pair whose next active SRTP send fails with `EHOSTUNREACH`, then `ENOBUFS`, stays `SecureReady`, keeps its thread running, and still delivers later audio. The send classifier and its errno allowlist are deleted (`is_candidate_route_error` stays for receive, and STUN detection stays only for Task 5's path tracking); both classifier tests (`candidate_route_errors_are_ignored_for_stun_or_teardown_only`, `local_send_failures_remain_fatal_in_active_and_teardown`) are replaced by counter tests showing OS errors (including `EPERM`), a non-OS error, and a short send are each counted and skipped in both phases. `fatal_teardown_send_retires_to_reusable_idle` changes to expect successful retirement, one counted failure, and a reusable idle worker. A teardown send failure during attempt replacement no longer fails the worker. Repeated identical failures produce one first-error event; a different errno or path produces another; the same failure in a later attempt produces a fresh first-error event.
**Files** — Modify: `src/net/direct/runtime.rs`.
**Verification** — `just test net::direct::runtime` passes; `just lint` exits 0.

#### Task 7: Report send failures in session stats

**Changes** — The worker's send-failure count reaches `stats` as a `send_failures` field in both TUI and headless session logs, through the shared counter path from Task 2; `docs/testing.md` describes it.
**Tests** — Red first: `stats_line_is_byte_exact` (`src/headless/events.rs`) expects the new field. `src/net/direct/runtime.rs`: the count survives attempt replacement (exact per-failure counting is owned by Task 6). `src/headless/direct.rs` and `src/app.rs`: with an injected send failure, an emitted stats record carries a non-zero `send_failures` in both frontends. `tests/direct_link_e2e.rs` asserts the field is present and zero on the clean loopback run.
**Files** — Modify: `src/net/direct/runtime.rs`, `src/headless/events.rs`, `src/headless/direct.rs`, `src/app.rs`, `tests/direct_link_e2e.rs`, `docs/testing.md`.
**Verification** — `just test` and `just test-direct` pass.

#### Task 8: Fail only the attempt on receive errors

**Changes** — A non-route receive error fails the current attempt through the attempt-level path instead of exiting the worker, and that attempt's whole UDP set is retired. Before the minter's next attempt, it binds a fresh UDP set on the same addresses, omitting any that no longer bind; TCP listeners and the link are unchanged. Socket I/O no longer exits the worker; the fatal-exit test trigger becomes a test-only internal fault that still exits the worker. The receive error, with errno and local address, and the minter's rebind result are logged.
**Tests** (`src/net/direct/runtime.rs`, in-process) — Red first: an injected non-route receive error on a joiner fails that attempt, leaves the thread running, logs the errno, and a following join on fresh sockets reaches `SecureReady`. A persistent injected receive error on a minter produces a bounded number of wakes over a fixed interval, then a replacement joiner admitted through the same link reaches `SecureReady`.
**Files** — Modify: `src/net/direct/runtime.rs`.
**Verification** — `just test net::direct` passes.

#### Task 9: Show a stopped worker as NetworkStopped

**Changes** — The session reports a terminal `NetworkStopped` once the worker thread has exited, disables mint and join, and never redials; the TUI shows "Networking stopped. Restart Resonance.". A minter whose worker has exited stops its signalling listener, so later joiners are refused at TCP. The log records the worker exit and the `NetworkStopped` transition.
**Tests** — Red first (`src/net/direct/session.rs`): a fake worker reporting exit yields `NetworkStopped` from idle, minter, and joiner roles, with no further activation calls, mint/join refused, and one `NetworkStopped` transition logged. `src/net/direct/runtime.rs`: after the injected internal fault, a bootstrap against the minter's link maps to `JoinError::Unreachable`, not `Rejected`. `src/ui/participants.rs` and app snapshot tests cover the label and disabled actions.
**Files** — Modify: `src/net/direct/runtime.rs`, `src/net/direct/session.rs`, `src/app.rs`, `src/ui/layout.rs`, `src/ui/participants.rs`, `src/ui/controls.rs` as the state enum requires.
**Verification** — `just test` passes.

#### Task 10: Report a failed media path as Unreachable

**Changes** — ICE disconnection before readiness is classified as a path failure, and the joiner shows "Unreachable" with its normal recovery behaviour; protocol and control validation failures and authenticated rejects still show "Rejected".
**Tests** — Red first (`src/net/direct/engine.rs`): `Disconnected` before readiness yields the path-failure error, not `Error::Control`. `src/net/direct/session.rs`: a fake failure with the path category maps to `Unreachable` on first join and to a scheduled retry during recovery; a protocol failure still maps to `Rejected`.
**Files** — Modify: `src/net/direct/engine.rs`, `src/net/direct/runtime.rs`, `src/net/direct/session.rs`.
**Verification** — `just test net::direct` passes.

#### Task 11: Rank and cap discovered addresses

**Changes** — Discovery returns at most 10 usable addresses in the agreed ranked order, with loopback only when alone; binding keeps that order instead of sorting, so candidate priority follows rank. The local cap is a separate limit from the remote candidate and link limits, which stay at 16. The link still encodes sorted endpoints.
**Tests** (`src/net/direct/runtime.rs`, unit) — Red first: a pure ranking function given interface addresses and an optional default-route address returns the default-route address first, then RFC 1918, then the remaining addresses including `100.64/10`, drops loopback when any other address exists, keeps it when alone, caps at 10, and is deterministic within a class. Binding preserves order. A remote candidate set of 16 is still accepted. An engine-level test shows the first bound address has the highest `a=candidate` priority in the generated SDP.
**Files** — Modify: `src/net/direct/runtime.rs`; possibly `src/net/direct/engine.rs` or `src/net/direct/sdp.rs` for the priority test.
**Verification** — `just test net::direct` and `just test-direct` pass; `just verify-topology` passes.

#### Task 12: Discover addresses on every activation

**Changes** — Startup no longer discovers addresses; every mint, join, and redial uses the ranked addresses current at that moment. A second mint returns the cached link when the ranked set is unchanged and retires and replaces it when the set changed, logging which. Headless mint and join use the same per-activation discovery, and each activation logs its discovery. Production uses ranked discovery; tests keep a test-only address source so existing fixtures stay deterministic on loopback.
**Tests** — Red first (`src/net/direct/runtime.rs`, in-process): with an injected address source that changes between two joiner activations, each activation binds the set current at that time. `src/net/direct/session.rs`: mint returns the identical URI for an unchanged set and a different URI after the set changes; relistening keeps the URI. Existing loopback fixtures in runtime, session, and headless tests migrate to the test-only source in the same commit. `src/call.rs` compose tests drop the discovery step.
**Files** — Modify: `src/net/direct/runtime.rs`, `src/net/direct/session.rs`, `src/net/direct/mod.rs`, `src/headless/direct.rs`, `src/call.rs`, `src/main.rs`.
**Verification** — `just test` and `just test-direct` pass.

#### Task 13: Retry room-full for 30 seconds

**Changes** — A `Full` arriving less than 30 s after the first `Full` of that join schedules an ordinary backoff retry, shown as "Redialling"; a `Full` at or after 30 s stops the joiner at "Room is full (2/2)". Other retryable results do not reset the window; success or a new join target does. Each scheduled retry logs its reason and delay, and the final room-full verdict logs the window's elapsed time.
**Tests** (`src/net/direct/session.rs`, unit with the controllable clock) — Red first: repeated `Full` at 0 s and 29 s keeps `Redialling` with retries scheduled; `Full` at 30 s yields `RoomFull` with no further retry; a retry scheduled at 29 s whose `Full` lands at 35 s yields `RoomFull`; `Full`, then `Busy` or unreachable, then `Full` after 30 s yields `RoomFull`; `Full` then success connects; a new join target after `Full` starts a fresh window. The existing recovery test is updated to the new rule.
**Files** — Modify: `src/net/direct/session.rs`.
**Verification** — `just test net::direct::session` passes.

#### Task 14: Join and redial without blocking

**Changes** — Joiner activation starts the TCP bootstrap in the background and returns immediately; the session applies the outcome on a later `status()`. A newer join, role change, or shutdown supersedes an in-flight attempt and discards its result, logging the supersession. Shutdown during an in-flight join completes within the existing bound. Headless join keeps a blocking start built on the same path.
**Tests** — Red first (`src/net/direct/session.rs`): with a fake worker whose join completes on demand, `join` returns while pending, `status()` reports `Connecting` then applies success or failure, and a superseded attempt's late result is ignored. `src/net/direct/runtime.rs`: joining a link whose endpoint is a TCP listener that accepts but never replies returns in well under 100 ms; with a controllable bootstrap, an old attempt's success and failure released after a newer join, and after a switch to minter, leave the newer attempt and listener untouched; shutdown during an in-flight attempt cancels it and completes within the shutdown bound.
**Files** — Modify: `src/net/direct/runtime.rs`, `src/net/direct/session.rs`, `src/main.rs` if the headless join path changes.
**Verification** — `just verify` passes.

#### Task 15: Document the two-host fault checklist

**Changes** — `docs/testing.md` gains the manual two-host checklist from the Proposed approach, marking TUI-only and headless steps, documents the session log's location and event families, and describes the new `NetworkStopped`, ranked-discovery, and room-full retry behaviour. Each checklist step names the log events that confirm it. `scripts/direct_link_diag.sh` generates a source of about two minutes so a fault fits mid-call. Delivered items are reflected in `TODO.md` where they appear.
**Tests** — None automated; `bash -n scripts/direct_link_diag.sh` checks the script parses. The checklist itself is the feedback checkpoint.
**Files** — Modify: `docs/testing.md`, `scripts/direct_link_diag.sh`, `TODO.md`.
**Verification** — `just verify` passes; the checklist runs end to end with a second Mac.
