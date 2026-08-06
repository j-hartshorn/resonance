> **Superseded:** [`../2026-08-06_automated-verification-gate/spec.md`](../2026-08-06_automated-verification-gate/spec.md) replaces this plan. This document is retained only as historical reference; do not implement it or treat its tasks as current.

# Plan: Automated software verification — Phase 1: Isolated-host secure headless gate

## Source

- Spec: `docs/2026-08-03_automated-software-verification/spec.md`, Phase 1

## Acceptance criteria

- `doctor isolated-direct-link` verifies that the local OrbStack/Docker adapter can build and run the scenario’s Linux image, supports its target architecture, can reserve two unthrottled peer CPU sets, can create a private bridge with distinct non-loopback IPv4 addresses and isolated loopback namespaces, and cleans up its probe resources. Missing or incompatible infrastructure is `environment_unavailable`, exits non-zero, and is never skipped or reported as product success.
- `run isolated-direct-link` repeats and records that exact preflight in the same invocation, then builds the current Resonance worktree for declared `linux/arm64` from `Cargo.lock` with a committed multi-stage recipe. Builder and runtime bases use immutable digests; Debian packages come from a dated immutable snapshot; Rust, native package versions, Dockerfile hash, exact build-context hash including non-ignored dirty/untracked files, product binary hash, and local image identifier are recorded. Cargo builds with `--release --locked`. This contract makes the tested binary’s inputs and output traceable; it does not promise a byte-identical OCI archive.
- The run records Git revision, dirty state, architecture, and CPU policy, and runs the unmodified public secure headless CLI in two unprivileged containers with inspected disjoint CPU sets and no CFS quota.
- The minter and joiner have separate filesystems and process lifecycles. The verifier copies the exact capability through a mode-restricted transient file only after `link_minted`; it never mounts one shared capability file into both peers.
- The independently parsed canonical capability contains a non-loopback endpoint matching the minter container’s bridge address. Because peer loopback namespaces are isolated, successful bootstrap and media prove a non-loopback route.
- Both processes reach secure readiness, assign seats `0` and `1` in the exact event order, exchange the distinct fixture tones through the production Opus/WebRTC/spatial path, deliver the non-frame-aligned final tail, report zero outbound/playout overflows, and exit `0` within the existing readiness-anchored bound.
- The minter’s original capability is mode `0600` while published and is absent after clean exit. The verifier removes the joiner copy, transient host copy, containers, network, volumes, and child processes on success, failure, timeout, interrupt, and panic.
- The verifier independently checks stdout, stderr, events, capability shape, file mode, event ordering, WAV format, duration, spectral isolation, channel relationship, tail delivery, and secret redaction without linking any Resonance module.
- Each run writes a redacted JSON manifest and concise summary under `target/verify/isolated-direct-link/<run-id>/`. The evidence classifies the result as `pass`, `environment_unavailable`, `harness_failure`, or `product_failure`; every non-pass result exits non-zero and blocks the required gate. Failures retain enough non-secret logs, events, topology metadata, and WAV artefacts for an agent to diagnose the first failed assertion. Capability files are never retained.
- The existing native product gate plus a successful isolated-host run supersede the documented physical smoke’s topology claim. Linux namespace evidence is not presented as Darwin interface-discovery evidence; physical LAN execution remains an optional environment diagnostic.
- Product source, wire formats, runtime interfaces, and release CLI do not change in this phase.

Result classification and precedence:

| Condition | Primary result |
| --- | --- |
| Daemon unavailable, unsupported architecture, insufficient disjoint CPU sets, or another failed scenario precondition | `environment_unavailable` |
| Image build, copy, inspection, process-control, evidence, or adapter operation fails; the verifier panics or is interrupted; actual peer CPU settings differ from the certified policy | `harness_failure` |
| A started Resonance process exits unexpectedly or any process, event, audio, overflow, cleanup-of-product-artefact, mode, topology, or secret-leak oracle fails | `product_failure` |
| Every precondition, operation, oracle, evidence write, and cleanup succeeds | `pass` |

The first non-cleanup failure remains primary. Later cleanup or evidence failures are recorded as secondary; if they are the only failure, the primary result is `harness_failure`. Unsafe text is never persisted even when evidence writing fails. `pass` exits `0`; every other result exits non-zero.

## Overall validation

Tool tests and local adapter gate:

```text
cargo fmt --manifest-path tools/verify/Cargo.toml -- --check
cargo clippy --manifest-path tools/verify/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path tools/verify/Cargo.toml
cargo run --manifest-path tools/verify/Cargo.toml -- doctor isolated-direct-link
cargo run --release --manifest-path tools/verify/Cargo.toml -- run isolated-direct-link
```

Expected: tool unit tests pass; the standalone scenario-specific doctor and the run’s repeated preflight certify the OrbStack adapter; the isolated-host scenario exits `0`, reports every assertion as passed, and leaves no running verifier-owned containers, networks, or volumes.

Existing product gate:

```text
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --release --test direct_link_e2e -- --test-threads=1
cargo tree -e features -i str0m
git diff --check
```

Expected: all existing deterministic, loopback, process, legacy, formatting, lint, and dependency-profile checks remain green; `str0m` retains only the selected AWS-LC provider.

Cleanup and redaction audit after the scenario:

```text
! docker ps -a --format '{{.Names}}' | rg '^resonance-verify-'
! docker network ls --format '{{.Name}}' | rg '^resonance-verify-'
! docker volume ls --format '{{.Name}}' | rg '^resonance-verify-'
! rg -n 'resonance://join/' target/verify/isolated-direct-link
```

Expected: no verifier-owned runtime resource remains and no retained artefact contains a complete capability URI. The tool’s stronger in-process scan also covers Base64url and hexadecimal forms of secret, context, and directional key material.

## Planning context

- The current public success scenario and its independent fixture/event/audio oracle are in `tests/direct_link_e2e.rs:177-258` and `tests/direct_link_e2e.rs:668-910`. Preserve that test; the new tool independently widens topology rather than moving or weakening loopback acceptance.
- Process spawning and failure/redaction checks are at `tests/direct_link_e2e.rs:316-420`; readiness and exit bounds are at `tests/direct_link_e2e.rs:552-632`; reap-on-drop ownership is at `tests/direct_link_e2e.rs:634-662`. `Drop` does not run under Rust’s default `SIGINT` termination, so the verifier needs an installed signal handler that requests cooperative cancellation before normal cleanup and evidence finalisation.
- Production direct mode calls interface discovery before constructing `SessionInput` (`src/main.rs:255-276`). The verifier must not inject addresses or use loopback-only helpers.
- Production capability endpoints come from paired per-address TCP/UDP binding (`src/net/direct/runtime.rs:930-1005`). Parsing the published endpoint set and matching the minter namespace address verifies this production path from outside.
- Headless source pacing starts only after secure readiness and sink output uses the hardware-free production renderer (`src/headless/direct.rs:203-359`). Containers require no sound-device emulation.
- The repository root ignores `target/`, which is the correct location for ephemeral evidence. Capability files must still be deleted explicitly rather than relying on ignored paths (`.gitignore`).
- The existing container research confirms that Linux builds need ALSA development headers despite device-free execution and that OrbStack supports the required bridge and future `NET_ADMIN`/netem operations (`docs/research/2026-07-20_containerised-network-testing.md`). Verify package names and image behaviour live during implementation.
- OrbStack’s current documentation describes Docker bridge networking and direct container IP connectivity. The first adapter may invoke Docker-compatible commands, but the verifier interface must not expose OrbStack-specific concepts.
- The project is not currently a Cargo workspace (`Cargo.toml`). Keep `tools/verify` an independent crate with its own lockfile in this phase rather than restructuring product builds.
- Add every tool dependency with `cargo add --manifest-path tools/verify/Cargo.toml`; do not hand-write remembered versions.
- Verification code follows the same Rust style guide and strict Clippy policy as product code (`docs/rust-api-style-guide.md`).

## Tasks

### Task 1: Certify the local container adapter

**Changes** — Create the independent verification crate, committed digest-pinned `linux/arm64` multi-stage recipe, immutable Debian snapshot configuration, and the closed `doctor isolated-direct-link` / `run isolated-direct-link` grammar. Implement result types, bounded command ownership, cleanup guards, and a signal handler installed before the doctor acquires its first resource; the first `SIGINT` requests cooperative cancellation, wakes bounded waits, runs the normal finaliser, and returns `harness_failure`. Implement the complete scenario-specific doctor preflight: Docker availability, declared platform, `cargo build --release --locked`, build-context and recipe hashes, resolved package and image identities, two disjoint unthrottled CPU sets, private bridge creation, distinct non-loopback addresses, loopback isolation, actual probe-container CPU inspection, and cleanup. Add the signal dependency from the live index with `cargo add`, not a remembered version. `run` remains non-passing until Task 4 composes the complete oracle.

**Tests** (`tools/verify/src/**`, unit; `tools/verify/tests/doctor.rs`, local adapter integration) — Red first on exact CLI parsing, unknown scenarios, invalid or unlocked build commands, changed declared build inputs, unavailable daemon, unsupported platform, insufficient CPU sets, quota/cpuset mismatch, adapter timeout, and cleanup failure. Run doctor as a child, wait until real probe resources exist, send `SIGINT`, and require `harness_failure` plus complete child/container/network/volume cleanup. Fake responses pin classification and primary/secondary precedence; the uninterrupted real doctor proves the installed adapter and checks the resolved product binary/image hashes.

**Files** — Create: `.dockerignore`, `tools/verify/Cargo.toml`, `tools/verify/Cargo.lock`, `tools/verify/container/Dockerfile`, `tools/verify/src/main.rs`, `tools/verify/src/cli.rs`, `tools/verify/src/result.rs`, `tools/verify/src/command.rs`, `tools/verify/src/docker.rs`, `tools/verify/src/build.rs`, `tools/verify/src/cleanup.rs`, `tools/verify/src/signal.rs`, `tools/verify/src/evidence.rs`, `tools/verify/tests/doctor.rs`.

**Verification** — `cargo fmt --manifest-path tools/verify/Cargo.toml -- --check && cargo clippy --manifest-path tools/verify/Cargo.toml --all-targets -- -D warnings && cargo test --manifest-path tools/verify/Cargo.toml && cargo run --manifest-path tools/verify/Cargo.toml -- doctor isolated-direct-link` — deterministic tests pass; the real doctor records immutable/hashed build inputs, resolved outputs, and two isolated unthrottled hosts; no `resonance-verify-*` resource remains.

### Task 2: Make retained evidence secret-safe

**Changes** — Add canonical capability decoding sufficient to derive the complete URI, secret, context, and directional-key forms in memory. Route every textual process, event, topology, manifest-detail, and summary artefact through one redaction boundary before persistence. Complete the result manifest and summary with exhaustive classification, first-failure precedence, secondary cleanup/evidence failures, safe fallback output, artefact hashes, and unconditional bearer-file destruction. `run isolated-direct-link` still cannot return `pass`.

**Tests** (`tools/verify/src/capability.rs`, `tools/verify/src/redaction.rs`, `tools/verify/src/evidence.rs`, unit and mutation-sensitive fixtures) — Red first on complete and partial URI material, Base64url and lower/upper hexadecimal secret/context/key forms, malformed capabilities, redaction before failed writes, each result class, product failure followed by cleanup failure, cleanup-only failure, panic/interruption classification, and a scanner failure. Assert persisted fixtures never contain the injected bearer material.

**Files** — Create: `tools/verify/src/capability.rs`, `tools/verify/src/redaction.rs`. Modify: `tools/verify/src/main.rs`, `tools/verify/src/result.rs`, `tools/verify/src/evidence.rs`, `tools/verify/Cargo.toml`, `tools/verify/Cargo.lock`.

**Verification** — `cargo test --manifest-path tools/verify/Cargo.toml redaction && cargo test --manifest-path tools/verify/Cargo.toml evidence` — every secret mutation is removed before persistence and every primary/secondary failure combination produces the specified class and non-zero status.

### Task 3: Pin the independent public-contract oracle

**Changes** — Independently generate the established distinct WAV fixtures and complete canonical capability, event JSONL, and sink WAV oracles without importing Resonance modules. Cover endpoint-to-minter-address matching, exact link/seat/readiness ordering, monotonic timestamps, zero outbound/playout overflows, 48 kHz stereo float format, readiness-relative duration, peer-tone isolation, channel relationship, non-frame-aligned tail delivery, bounded shutdown, stdout/stderr, mode `0600`, and original-link cleanup.

**Tests** (`tools/verify/src/capability.rs`, `tools/verify/src/events.rs`, `tools/verify/src/audio.rs`, unit and mutation-sensitive fixtures) — Red first on malformed or non-canonical capabilities, wrong namespace endpoint, event reorder/duplication/backwards time, non-zero overflow, silent/wrong-tone/wrong-channel/truncated/overlong sinks, absent tail, unexpected process output/status, mode mismatch, and stale original link. Independently mutate every oracle input so each assertion is shown to fail.

**Files** — Create: `tools/verify/src/fixture.rs`, `tools/verify/src/events.rs`, `tools/verify/src/audio.rs`. Modify: `tools/verify/src/capability.rs`, `tools/verify/Cargo.toml`, `tools/verify/Cargo.lock`.

**Verification** — `cargo test --manifest-path tools/verify/Cargo.toml oracle` — the valid independent fixture passes and every single-contract mutation fails at its named assertion.

### Task 4: Compose the isolated-host release scenario

**Changes** — Implement the only path by which `run isolated-direct-link` can return `pass`: reuse Task 1’s signal/cancellation finaliser and repeat its exact preflight in the same invocation; create separate peer filesystems and inspected peer containers on the certified CPU sets; start the minter through the public CLI; wait for flushed `link_minted`; inspect mode and topology; transfer the exact capability through a mode-restricted transient host file; start the joiner; apply Task 3’s complete readiness-relative oracle; persist only Task 2’s redacted evidence; and tear down every child, capability copy, transient file, container, network, and volume through the same finaliser on success, failure, panic, or cancellation. Interrupted runs finish as `harness_failure`. Any actual peer cpuset/quota mismatch is `harness_failure`; any post-preflight overflow is `product_failure`.

**Tests** (`tools/verify/src/scenario.rs`, unit; `tools/verify/tests/isolated_direct_link.rs`, process and real-container integration) — Red first on ordering, separate capability copies, bounded readiness/exit, image-build/copy/inspection failure, early/non-zero peer exit, each behavioural oracle, and result precedence. Run the verifier as a child and exercise timeout, failed transfer, failed oracle, and `SIGINT` after resources and bearer files exist; use private test failure injection plus `catch_unwind` after each owned-resource boundary. Every path asserts no verifier/peer child, `resonance-verify-*` container/network/volume, or capability/transient file survives and every retained artefact is redacted.

**Files** — Create: `tools/verify/src/scenario.rs`, `tools/verify/tests/isolated_direct_link.rs`. Modify: `tools/verify/src/main.rs`, `tools/verify/src/command.rs`, `tools/verify/src/docker.rs`, `tools/verify/src/cleanup.rs`, `tools/verify/src/signal.rs`, `tools/verify/src/evidence.rs`, `tools/verify/src/fixture.rs`, `tools/verify/src/events.rs`, `tools/verify/src/audio.rs`, `tools/verify/src/capability.rs`.

**Verification** — `cargo test --manifest-path tools/verify/Cargo.toml && for run in 1 2 3 4 5; do cargo run --release --manifest-path tools/verify/Cargo.toml -- run isolated-direct-link || exit 1; done` — all fault paths clean up and classify correctly, then five serial real runs pass the complete oracle without leaked material, stale resources, overflow, or timing failure.

### Task 5: Replace the manual software release gate

**Changes** — Document the verification tool, result classes, prerequisites, evidence paths, secret policy, failure diagnosis, and exact local commands. Replace the physical smoke’s portable topology claim with the existing native product gate plus `doctor isolated-direct-link` and `run isolated-direct-link` in every active secure-link document. Reclassify physical LAN execution as an optional environment diagnostic, distinguish Linux namespace evidence from Darwin interface-discovery evidence, and state that this supersedes the original secure-link plan’s historical manual step. Add the tool gate to active overall validation without weakening existing release E2E or dependency checks.

**Tests** (documentation command audit; complete product and verifier gates) — Run every documented command verbatim. Run `DOCKER_HOST=unix:///tmp/resonance-verify-no-daemon.sock cargo run --manifest-path tools/verify/Cargo.toml -- doctor isolated-direct-link` and assert non-zero status plus `environment_unavailable`, without stopping OrbStack. Prove a clean passing run leaves only redacted evidence and audit all active docs for stale claims that a physical two-host smoke is required.

**Files** — Create: `tools/verify/README.md`. Modify: `docs/testing.md`, `docs/2026-07-24_secure-direct-link-webrtc/spec.md`, `docs/2026-07-24_secure-direct-link-webrtc/phase-1_plan.md`.

**Verification** — Run all commands under Overall validation, then `! rg -n 'required release smoke|Manual two-host IPv4 LAN smoke|Manual two-host LAN smoke|real LAN smoke tests are required' docs/testing.md docs/2026-07-24_secure-direct-link-webrtc/spec.md docs/2026-07-24_secure-direct-link-webrtc/phase-1_plan.md` — product and verifier gates pass, cleanup/redaction audits are clean, and active documentation no longer requires a physical two-host software smoke.
