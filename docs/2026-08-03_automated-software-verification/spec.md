> **Superseded:** [`../2026-08-06_automated-verification-gate/spec.md`](../2026-08-06_automated-verification-gate/spec.md) replaces this design. This document is retained only as historical reference; do not implement it or treat its requirements as current.

# Spec: Automated software verification

## Context

Resonance has strong deterministic tests at its codec, WebRTC engine, bootstrap, runtime, filesystem, rendering, and process seams. Phase 1 secure direct-link acceptance still ends with a manual two-host IPv4 LAN smoke because both release-binary processes in `tests/direct_link_e2e.rs` run on one machine. That smoke adds one software claim: production interface discovery and direct TCP/UDP connectivity work across distinct IPv4 hosts rather than through a shared loopback namespace.

The future product widens the same verification problem. Secure TUI mint/join, clipboard handling, recovery, process suspension, capacity denial, and later multi-peer scenarios are awkward to verify manually and expensive to repeat reliably. Human testing should be reserved for subjective perception and arbitrary user environments, not protocol, lifecycle, UI state, or software-adapter correctness.

This change introduces one software-only verification system. It drives unmodified release binaries through public process interfaces, starts with isolated Linux hosts under OrbStack on macOS, and grows through controlled network faults, PTY-driven TUI flows, native macOS software adapters, and automated CI/soak execution. The existing native test suite remains required. Passing the isolated-host baseline replaces only the physical smoke’s cross-namespace topology claim; together they form the required software release gate.

## Goals

- Replace the manual two-host Phase 1 topology smoke with a repeatable automated test using real release binaries in separate network namespaces with non-loopback IPv4 addresses, without claiming Linux containers prove Darwin-specific behaviour.
- Provide one deep verification module with a small scenario interface, bounded process ownership, independent public-contract parsers, and redacted machine-readable evidence.
- Reuse the same scenario and evidence model for future secure TUI, clipboard, recovery, capacity, degraded-network, native macOS, and multi-peer verification.
- Keep product code free of verification-only transport, clock, network, or debug interfaces unless a later product capability supplies independent evidence for such a seam.
- Make every automated failure diagnosable by an agent from retained logs, events, topology metadata, and audio artefacts without exposing capability secrets.
- Reduce human acceptance to subjective audio/spatial perception and compatibility with an arbitrary user’s hardware, firewall, router, or network policy.

## Non-goals

- Proving that Resonance works through every physical router, firewall, VPN, Wi-Fi isolation policy, NAT, or user machine configuration.
- Adding STUN, TURN, NAT traversal, IPv6, Internet reachability, or network behaviour outside the direct-host product contract.
- Introducing microphones, speakers, USB interfaces, acoustic fixtures, or any other dedicated hardware dependency.
- Claiming subjective voice naturalness, spatial realism, or interaction feel from automated measurements.
- Replacing focused codec, DSP, capability, bootstrap, SDP, engine, runtime, filesystem, or UI tests with only process tests.
- Extracting the direct runtime into a generic transport abstraction or simulated network solely for test speed.
- Building a general chaos language, arbitrary topology DSL, or speculative N-peer framework before a product slice needs it.
- Making OrbStack a product dependency; it is the first local verification adapter behind a provider-neutral harness interface.

## Key discoveries

- Secure headless mode already exposes a deep external seam: a real binary accepts file source/sink/event paths and either mints or joins a capability file (`src/cli.rs:5`, `src/main.rs:222-310`).
- The release process E2E independently generates fixtures, parses capability and JSONL formats, reaps children, analyses stereo WAVs, and verifies event order, rendered tones, duration, tail delivery, overflow counters, redaction, file mode, and cleanup (`tests/direct_link_e2e.rs:1-420`, `tests/direct_link_e2e.rs:540-910`).
- The current release process E2E launches both children on one host and therefore does not prove that a non-loopback candidate is reachable across separate network namespaces (`tests/direct_link_e2e.rs:177-258`).
- Production direct mode discovers actual interfaces before preparing or joining a session (`src/main.rs:255-276`), while capability publication binds paired TCP/UDP resources for the retained addresses (`src/net/direct/runtime.rs:930-1005`).
- `docs/testing.md:35-47` names the physical two-host run as a topology smoke, not as unique evidence for authentication, encryption, audio quality, or failure handling.
- Headless mode is device-free even though Linux builds still require CPAL’s ALSA build dependencies; the existing container research records the native-build and realtime scheduling constraints (`docs/research/2026-07-20_containerised-network-testing.md`).
- OrbStack documents Docker bridge networking and direct container IP connectivity; the earlier container research also verified `NET_ADMIN` and `tc netem` against its Linux VM. Exact installed versions are volatile environment evidence and belong in `doctor` output.
- The repository has no checked-in CI workflow, so the first adapter should be a local command rather than coupling the verification interface to a CI provider.
- Current TUI tests exercise `App` and Ratatui `TestBackend`, but no test drives the release binary through a PTY (`src/app.rs:463-539`, `src/ui/layout.rs:387-783`).
- Phase 2 already plans private fake factories for startup, clipboard, terminal cleanup, and direct-session recovery; a later PTY process layer should complement those tests rather than replace them (`docs/2026-07-24_secure-direct-link-webrtc/phase-2_plan.md`).

## Proposed approach

### Verification module

Create an independent Rust tool under `tools/verify/`. It does not link Resonance internals. Its stable interface begins with:

```text
cargo run --manifest-path tools/verify/Cargo.toml -- doctor isolated-direct-link
cargo run --manifest-path tools/verify/Cargo.toml -- run isolated-direct-link
```

`doctor <scenario>` verifies the selected environment can execute that exact scenario and is available as a standalone diagnostic. `run <scenario>` repeats the same scenario-specific preflight in its own invocation, records it in the run evidence, then owns the complete lifecycle and returns success only after all behavioural assertions pass. Both commands classify their result as `pass`, `environment_unavailable`, `harness_failure`, or `product_failure`; every non-pass result exits non-zero and blocks a required release run. `environment_unavailable` is limited to that invocation’s failed preconditions, `harness_failure` to verifier or adapter operations, and every failed behavioural oracle after the in-run preflight passes is `product_failure`. An unavailable adapter is never a skip. Future phases add closed, named scenarios to both commands; they do not expose arbitrary container or network-control arguments.

The tool is a deep module. Its small interface hides release-image construction, Docker/OrbStack commands, isolated hosts, process deadlines, capability transfer, fixture generation, event and WAV parsing, topology inspection, secret handling, cleanup, and evidence generation. OrbStack is the first driven adapter. Future GitHub Actions, native Linux, and native macOS runners invoke the same scenario interface and consume the same evidence schema.

### Isolated-host execution

The initial scenario builds the current Resonance worktree as a Linux release binary from `Cargo.lock` using a committed multi-stage recipe. Its base image is pinned by immutable digest, its Rust toolchain and native package set are explicit, and the resolved image digest and target architecture enter the evidence. `doctor` rejects architectures outside the recipe’s declared platform set.

The scenario creates a private Docker bridge and two peer containers, each with its own network namespace, loopback device, non-loopback IPv4 address, filesystem, and process lifecycle. It runs serially, gives each peer a dedicated virtual CPU where the adapter supports pinning, and applies no CFS CPU quota; `doctor` rejects a configuration that cannot provide two unthrottled peer CPU sets. The selected CPU policy enters the evidence. Resonance containers run unprivileged; later network-control helpers receive `NET_ADMIN`, not the application containers.

The minter runs the public secure headless command with deterministic source, sink, and event files. After `link_minted`, the harness copies the exact capability through a mode-restricted transient host file into the joiner’s separate filesystem, then starts the joiner through the public CLI. The peers cannot reach each other through loopback. Successful TCP bootstrap and bidirectional UDP/SRTP therefore prove use of a non-loopback namespace route.

The harness independently parses the capability shape without retaining or displaying its secret. It requires at least one canonical endpoint matching the minter container’s non-loopback address. It never supplies discovered addresses to Resonance and never bypasses production interface enumeration, socket binding, candidate generation, capability parsing, signalling, or media.

### Behavioural oracle

Phase 1 re-derives the public contract in the independent tool, following `tests/direct_link_e2e.rs` without importing product modules:

- both release processes reach secure readiness and exit `0` inside readiness-anchored bounds;
- the minter emits `link_minted` first and removes only its owned original capability on clean exit;
- `seat_assigned` immediately precedes `peer_connected`, with minter seat `0`, joiner seat `1`, identical timestamps, and exactly one readiness transition per process;
- event timestamps are monotonic and outbound/playout overflow counters remain zero;
- sinks are stereo 48 kHz float WAVs with the expected duration, distinct peer tones, channel relationship, and non-frame-aligned tail delivery;
- stdout and stderr satisfy the public success contract;
- capability URI, secret, derived context, and directional key fragments do not appear in retained diagnostics or events;
- container topology proves distinct namespaces and non-loopback addresses.

Focused unit and loopback tests remain the primary evidence for exact HMAC, SDP, DTLS, encrypted-wire, mutation-drain, and race semantics. The isolated-host scenario adds topology and production-composition evidence; it does not duplicate every lower-level failure case.

### Evidence and secret handling

Every run creates `target/verify/<scenario>/<run-id>/`. A machine-readable manifest records the result classification, scenario version, source revision, dirty-worktree state, tool version, resolved image digest, host/container architecture, CPU policy, namespace addresses, start/end times, assertions, process statuses, and artefact hashes. A concise text summary distinguishes unavailable infrastructure, verifier failure, and product failure, then points an agent to the first failed assertion.

Events, stdout, stderr, topology inspection, and sink WAVs are retained on failure. Successful runs may retain the manifest, summary, event logs, and hashes while deleting bulky intermediate files. Capability files are always deleted. Before any textual artefact is retained, the harness scans for the complete URI plus Base64url and hexadecimal forms of the secret, context, and directional keys. If leakage is detected, it records the channel and assertion failure in a redacted manifest and stores only a redacted copy.

All children, containers, networks, volumes, and transient files are owned by cleanup guards. Timeout, assertion failure, panic, interrupt, or normal exit must reap processes and remove infrastructure. A `--keep` escape hatch is deliberately deferred until a concrete debugging need proves it can be added without retaining secrets.

### Verification tiers

The system widens through adapters and named scenarios rather than new product test interfaces:

1. **Isolated headless hosts** run real release binaries in separate Linux namespaces and prove non-loopback host candidates, capability transfer, encrypted audio outcomes, and evidence.
2. **Controlled headless failures** apply one named setup blockage and one active route-loss scenario through a privileged helper while application containers remain unprivileged. They assert the existing finite headless process’s bounded exit, event, and redaction contract; recovery is not claimed before the product supplies it.
3. **Whole-application success** drives one secure TUI mint/join flow through PTYs. A container-local PipeWire graph supplies virtual source and sink nodes through ALSA to CPAL, allowing fixture injection and output capture without product hooks or physical devices.
4. **Whole-application recovery** widens the PTY scenario only after product Phase 2 ships, covering suspension, relisten/redial, capacity denial, role switching, and terminal cleanup against its declared state machine.
5. **Native macOS composition** drives one native mint/join flow using real `pbcopy`, PTYs, and a pinned software virtual-audio device. An OrbStack peer supplies the isolated remote endpoint where needed; no dedicated hardware enters the gate.
6. **Automated fast gate** invokes the same named scenarios from one CI provider adapter and archives the same redacted evidence.
7. **Scheduled soak** separately exercises longer controlled-network and virtual-audio runs so infrastructure-sensitive performance evidence does not destabilise the fast functional gate.

The required release suite after Phase 1 is the existing native product gate plus the isolated Linux topology scenario. This supersedes the original secure-link plan’s manual validation step and demotes physical LAN execution to an optional environment diagnostic. It does not turn Linux interface discovery into evidence for Darwin interface discovery.

## Key decisions & tradeoffs

- Use real binaries in isolated network namespaces first: gain the missing topology evidence without changing product code.
- Use an independent Rust tool rather than shell: accept a small second crate for typed process ownership, reusable audio analysis, and maintainable PTY growth.
- Keep the tool independent from Resonance internals: duplicate the public-contract oracle deliberately so product and verifier cannot share the same parsing bug.
- Start locally on OrbStack: optimise iteration on the current macOS development environment while keeping the harness interface provider-neutral.
- Permit privileged network-control helpers but keep Resonance containers unprivileged: isolate test authority from the application under test.
- Replace the physical smoke’s topology claim after isolated-host acceptance, while retaining existing native product tests: treat arbitrary LAN compatibility as environment certification and keep Linux/Darwin platform claims separate.
- Defer controlled network faults from Phase 1: first prove the happy non-loopback vertical slice before widening topology.
- Defer a sans-I/O `DirectMachine` extraction: current engine/runtime tests already cover policy deeply, and testability alone does not justify an invasive runtime seam.
- Add PTY tests only after the secure TUI exists: do not build a verifier for speculative screen or key contracts.
- Keep the entire system software-only: virtual audio may verify software adapters, but physical and perceptual claims remain outside the release gate.
- Use named scenarios rather than a topology DSL: closed interfaces keep assertions intentional and evidence comparable.

## Risks / unknowns

- Realtime release audio can still be affected by OrbStack VM scheduling even with serial execution, dedicated virtual CPUs, no CFS quota, and readiness-relative analysis. The fast gate cannot reliably distinguish host contention from product overflow, so any overflow after the same `run` invocation’s preflight certifies the CPU policy is conservatively a release-blocking `product_failure`; the verifier must not guess and reclassify it as infrastructure.
- Linux container builds need the resolved native dependencies of unconditional CPAL and audio crates. The committed digest-pinned recipe must declare them and build from the current lockfile rather than rely on host state.
- OrbStack’s network stack is a Linux VM and cannot prove Darwin socket behaviour. Existing native tests remain required; the later native composition phase widens outside-in platform evidence.
- A user-defined Docker bridge proves separate namespaces and non-loopback routing, but not an arbitrary physical switch, router, or firewall. That claim is explicitly excluded.
- The independent verifier will duplicate some fixture and oracle code. Premature shared test support would weaken independence; consolidation should wait for a third genuine caller.
- Capability copying through the host creates a transient bearer secret. Cleanup and redaction must be correct even when the verifier is interrupted.
- PipeWire/ALSA and macOS virtual-audio dependencies need current API and platform research before their phase plans are approved; Phase 1 must not scaffold them early.
- Hosted or self-hosted automation can introduce infrastructure failures. The result taxonomy makes these release-blocking without misreporting them as product assertions or silently skipping them.

## Dependencies

- Current secure behaviour and acceptance: `docs/2026-07-24_secure-direct-link-webrtc/spec.md` and `docs/2026-07-24_secure-direct-link-webrtc/phase-1_plan.md`.
- Future TUI and recovery behaviour: `docs/2026-07-24_secure-direct-link-webrtc/phase-2_plan.md`.
- Existing test architecture and current manual smoke: `docs/testing.md`.
- Container feasibility and realtime constraints: `docs/research/2026-07-20_containerised-network-testing.md`.
- OrbStack’s Docker-compatible Linux container runtime and bridge networking. Current documentation: `https://docs.orbstack.dev/docker/network` and `https://docs.orbstack.dev/architecture`.
- Docker CLI and image/build primitives exposed by OrbStack; exact commands remain private to the verification adapter.
- Rust crates for the independent tool are selected from the live index with `cargo add` when each phase first needs them.

## Phase outline

1. **Isolated-host secure headless gate** — One local command under OrbStack builds the release binary, runs a minter and joiner in separate Linux network namespaces, transfers the capability, verifies the complete secure headless success contract, emits redacted evidence, and supersedes the physical smoke’s portable topology claim.
2. **Bounded headless network failures** — Add one setup-reachability blockage and one active route-loss scenario with exact finite-process exit, event, deadline, cleanup, and redaction outcomes; do not claim recovery.
3. **PTY secure TUI success** — After secure TUI delivery, prove one release-binary mint/join flow through PTYs and a PipeWire/ALSA virtual-audio graph, including clipboard, readiness status, bidirectional fixture audio, clean exit, and terminal restoration.
4. **PTY recovery and capacity** — Widen the working TUI flow to suspension, relisten/redial recovery, third-peer denial, role switching, and failure recovery after the product state machine exists.
5. **Native macOS composition** — Prove one native mint/join flow through real `pbcopy`, PTYs, and a pinned software virtual-audio device against an isolated OrbStack peer, covering Darwin discovery/routing and filesystem cleanup without dedicated hardware.
6. **Automated fast gate** — Add one CI provider adapter that runs the required fast scenarios and publishes their redacted evidence without changing scenario semantics.
7. **Scheduled soak** — Add separately scheduled controlled-network and virtual-audio runs with explicit warm-up, CPU policy, duration, and non-blocking escalation rules.
