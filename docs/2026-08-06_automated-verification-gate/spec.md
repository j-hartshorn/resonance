# Spec: Local automated verification

## Context

Resonance already has strong deterministic and process-level verification. In particular, `tests/direct_link_e2e.rs` drives two release binaries through the public secure headless interface and verifies capability exchange, secure readiness, bidirectional spatial audio, bounded lifecycle, admission failures, redaction, and cleanup. Both processes run in one host network namespace, so the automated suite did not prove that production interface discovery publishes a reachable non-loopback address or that direct TCP/UDP works between isolated hosts.

`docs/testing.md` left that single topology claim to a manual two-host IPv4 LAN smoke. The previous automated-verification spec widened this gap into a general verification platform before delivering the scenario itself. Its stopped implementation built substantial environment certification, evidence, redaction, cleanup, and verifier-fault machinery while `run` still had no product oracle.

The isolated topology scenario is now a root integration test using two unmodified Linux release binaries in separate Docker network namespaces. During implementation it exposed and pinned one real Linux cross-candidate routing bug. The remaining work makes the repository's common development and verification commands discoverable through one `Justfile` and documents them as manually invoked local checks.

GitHub-hosted automation is deliberately excluded. The repository is private, the owner requires no possible metered spend, and hosted jobs consume the account's included allowance before becoming billable. Hard-capped hosted usage, a self-hosted runner, a local hook, and a scheduler were considered and rejected. Verification runs only when a developer invokes it.

This spec supersedes `docs/2026-08-03_automated-software-verification/spec.md` and its Phase 1 plan.

## Goals

- Provide one documented `Justfile` for routine build, run, format, lint, test, and verification commands.
- Keep the established native product gate available as one local `just verify` command on macOS.
- Replace the manual smoke's portable topology claim with one repeatable `just verify-topology` scenario using separate Linux network namespaces and non-loopback IPv4 addresses.
- Provide `just verify-all` as the explicit complete local software gate.
- Keep the topology test limited to evidence not already supplied by `tests/direct_link_e2e.rs`.
- Remove the stopped general-purpose verifier so the maintained verification surface stays small.

## Non-goals

- Running verification automatically, blocking pushes or merges, publishing a GitHub check, or retaining remotely visible results.
- Adding GitHub Actions, another hosted CI provider, a self-hosted runner, git hook, scheduler, daemon, or billing configuration.
- Building a verification framework, provider abstraction, scenario language, `doctor` command, evidence schema, result taxonomy, or artefact-retention system.
- Reimplementing the existing exact event, audio, lifecycle, admission, redaction, or failure oracles in a second crate.
- Certifying reproducible builds, dependency provenance, container hardening, CPU isolation, realtime performance, or zero overflow under contention.
- Adding controlled network faults, PTY-driven TUI tests, virtual audio devices, native macOS composition tests, or soak infrastructure.
- Proving Darwin interface discovery, physical LAN compatibility, arbitrary routers, firewalls, VPNs, Wi-Fi policies, NAT traversal, hardware behaviour, or subjective audio quality.
- Replacing human checks for real devices, arbitrary environments, or the spatial-perception experiment.

## Key discoveries

- The release process success test already verifies secure readiness, role seats, bidirectional spatial tones, final-tail delivery, zero overflows, bounded exit, and owned-link cleanup (`tests/direct_link_e2e.rs:182`).
- That test launches both binaries on the same host through the public secure headless CLI (`tests/direct_link_e2e.rs:316`).
- Headless production startup discovers real IPv4 interfaces before minting or joining; it does not accept injected test addresses (`src/main.rs:129`).
- Production discovery enumerates usable interfaces (`src/net/direct/runtime.rs:1271`), and capability publication retains only addresses for which both UDP and TCP binding succeed (`src/net/direct/runtime.rs:3141`).
- Linux returns `EINVAL` when a loopback-bound UDP candidate socket probes the other container's bridge address. Candidate STUN and teardown sends may ignore that route error, while receive errors and active non-STUN sends remain fatal (`src/net/direct/runtime.rs:3176`).
- The active testing guide describes the physical two-host run as a directly reachable IPv4 LAN smoke and excludes NAT, relays, IPv6, Internet reachability, and arbitrary topology (`docs/testing.md:39`).
- The repository has no checked-in workflow under `.github/workflows/`; existing gates are documented commands rather than an enforced service.
- The root package already depends on `base64` and `hound`, so the topology test can minimally decode capability endpoints and inspect WAV samples without a second crate (`Cargo.toml:8`, `Cargo.toml:16`).
- Headless execution needs no audio device, while Linux compilation still needs CPAL's ALSA build dependencies (`docs/research/2026-07-20_containerised-network-testing.md:9`).
- The stopped verifier's `run` path reported that its product oracle was deferred after completing its adapter preflight (`automated-software-verification:tools/verify/src/main.rs`, preserved at `2b55ae8`).
- GitHub Actions usage is unlimited and free for standard hosted runners only in public repositories. Private repositories consume an included allowance and can incur metered charges; that does not satisfy this repository's zero-spend constraint ([GitHub Actions billing](https://docs.github.com/en/billing/concepts/product-billing/github-actions)).

## Proposed approach

### Justfile command surface

Add one root `Justfile`. Running `just` with no recipe lists the available recipes and their descriptions. The file exposes only commands already used by the project:

- `just build` — build the debug binary with `cargo build`.
- `just run *args` — run the application through `cargo run --`, forwarding optional application arguments.
- `just fmt` — format Rust sources with `cargo fmt`.
- `just fmt-check` — check formatting without writing files.
- `just lint` — run Clippy across all targets and features with warnings denied.
- `just test *args` — run `cargo test`, forwarding optional test-filter arguments.
- `just test-direct` — run the serial release direct-link process E2E.
- `just verify` — run formatting, lint, ordinary tests, the release direct-link E2E, and the selected `str0m` feature audit.
- `just verify-topology` — run the ignored isolated-host Docker scenario.
- `just verify-all` — run `verify` followed by `verify-topology`.

Recipes remain thin command aliases. They do not inspect the environment, classify results, retain evidence, hide underlying commands, or install dependencies. `docs/testing.md` documents every recipe and keeps the raw Cargo equivalents for the two verification gates.

### Native product gate

`just verify` executes the established product gate without changing its semantics:

```text
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --release --test direct_link_e2e -- --test-threads=1
cargo tree -e features -i str0m
```

It is intended to run on the supported native macOS development platform. Failure of any command fails the recipe. Nothing invokes it automatically.

### Isolated-host topology scenario

The ignored root integration test `tests/isolated_direct_link_e2e.rs` and multi-stage Linux Dockerfile under `tests/isolated_direct_link/` build the current checkout with `cargo build --release --locked`. The image contains the unmodified `resonance` release binary plus required runtime libraries. The recipe records no package inventory or provenance evidence and makes no byte-reproducibility claim.

The test owns one private Docker bridge and two containers with unique names. Each container gets a separate network namespace, filesystem mount, and process lifecycle. The test generates deterministic mono WAV sources in separate peer directories, starts the minter through the public headless CLI, waits for capability publication, copies those exact bytes into the joiner's separate directory, and starts the joiner through the same public CLI.

The scenario asserts only the new outside-in claim and a coarse end-to-end success signal:

- Docker inspection reports distinct, non-loopback bridge IPv4 addresses for the two containers.
- A minimal independent capability decoder finds an endpoint whose IP equals the minter's bridge address.
- Both event logs contain `peer_connected`.
- Both containers exit successfully within 15 seconds of starting the minter.
- Both output WAVs contain finite, non-silent peer audio.
- The minter removes its owned capability after clean exit.

The scenario does not repeat exact event ordering, seat assignment, spectral isolation, channel ratios, duration, tail, overflow, failure, or product-redaction assertions. Those remain owned by `tests/direct_link_e2e.rs` and focused product tests.

The test never includes the capability in an assertion message, command argument, retained log, or ordinary test output. It uses generic capability-parse failures, transfers the file through private mounted peer directories, and deletes transient copies after success, ordinary failure, or panic unwind. Container stdout and stderr are reported on failure only after replacing the exact capability URI and encoded payload; existing product tests remain responsible for broader product-redaction behaviour.

A scoped cleanup guard removes the two containers, bridge, and peer directory after success, ordinary failure, or panic unwind. It uses one unique invocation prefix so interrupted local resources and files are identifiable and cannot be confused with unrelated resources. Rust's default SIGINT termination does not run destructors, so an interrupted run may leave its uniquely named Docker resources and private temporary peer directory, including the transient capability. `docs/testing.md` supplies matching inspection and cleanup commands.

The 15-second call deadline starts immediately before the minter container starts and ends when both peer containers have exited; image build and topology setup are outside that realtime bound. The Docker image build has a 15-minute command bound and other Docker control and cleanup commands have a 30-second bound each. These limits use one small child-process wait helper rather than a general command runner.

The direct commands are:

```text
just verify-topology
cargo test --release --test isolated_direct_link_e2e -- --ignored --test-threads=1
```

Docker absence or incompatibility is a clear failure when either explicit command is invoked, never a passing skip. Ordinary `cargo test` and `just test` do not invoke Docker because the scenario is ignored.

### Invocation model

All recipes are manual. The usual complete check before merging or releasing is `just verify-all`; a developer may run `just verify` more frequently and reserve `just verify-topology` for topology-sensitive changes. There is no claimed schedule, branch event, enforcement, or remote status.

A Linux namespace pass replaces only the repeatable software-topology portion of the manual LAN smoke. A physical two-host run remains an optional environment diagnostic, not a release requirement and not evidence duplicated by the local gate.

## Key decisions & tradeoffs

- Use a thin `Justfile`: gain discoverable commands without hiding Cargo or creating another verification product.
- Keep invocation manual: accept human cadence and no merge enforcement to preserve repository privacy and eliminate any metered-service path.
- Reject hard-capped hosted Actions: even a fail-closed zero-dollar budget consumes a shared allowance and introduces remote configuration that is unnecessary for a personal local gate.
- Reject self-hosted Actions: avoid granting a repository runner access to a development machine and avoid uptime, upgrade, and cleanup operations.
- Reject hooks and scheduling: do not run expensive realtime or Docker work implicitly.
- Use an ignored root integration test rather than `tools/verify`: keep orchestration beside the process E2E it widens and avoid a second verification crate.
- Assert coarse non-silent peer audio rather than duplicate the exact audio oracle: prove the remote media path completed and leave audio quality to the existing release E2E.
- Parse only capability version, shape, and endpoint addresses: independently prove production publication selected the minter bridge address without deriving or retaining key material.
- Treat Linux cross-candidate `EINVAL` as send-specific: let ICE discard an invalid candidate route without concealing receive faults or active media failures.
- Use ordinary Docker build inputs rather than immutable image and package attestation: test current behaviour, not supply-chain reproducibility.
- Keep basic scoped cleanup but reject a cleanup framework: handle expected exits and make interruption leftovers obvious instead of testing every harness failure permutation.
- Delete the stopped verifier rather than salvage its modules: retain its platform discoveries in this spec, not its old requirements in code.
- Keep physical LAN execution optional: Linux namespaces prove non-loopback software routing, not arbitrary user environments or Darwin networking.

## Risks / unknowns

- Manual verification can be forgotten and produces no shared status. This is an explicit tradeoff, not a gate guarantee.
- `just` is a local prerequisite not managed by Cargo. The raw commands remain documented when `just` is unavailable.
- Building Resonance and pacing realtime audio inside Docker may be slower or noisier than native execution. The topology oracle deliberately avoids overflow and exact timing assertions, but the process retains a bounded lifecycle.
- The Docker image depends on network access for Rust, Debian, crates.io, and the pinned Git dependency during a cold build.
- Docker or base-image changes may break native dependencies or bridge behaviour. An explicit failure remains visible through ordinary command output.
- A Linux bridge cannot prove macOS interface discovery or physical network policy. The native product gate and optional real-environment diagnostic retain those separate claims.
- Local interruption can leave uniquely named Docker resources and a private temporary peer directory containing the transient capability because the minimal test does not install signal handlers. The active guide documents removal.

## Dependencies

- Existing public headless interface and process oracle: `tests/direct_link_e2e.rs` and `docs/testing.md`.
- Existing production discovery and paired socket binding: `src/main.rs` and `src/net/direct/runtime.rs`.
- Existing container feasibility findings: `docs/research/2026-07-20_containerised-network-testing.md`.
- A recent `just` command runner for `Justfile` recipes; raw Cargo commands remain supported.
- A Docker-compatible daemon for `verify-topology`.
- Existing root dependencies `base64` and `hound`; no new Rust dependency.

## Plan

### Acceptance criteria

- Running `just` lists every basic development and verification recipe with a useful description.
- `just build`, `just fmt`, `just fmt-check`, `just lint`, `just test`, and `just test-direct` invoke the documented Cargo commands and propagate failures.
- `just run` forwards optional application arguments after Cargo's `--` boundary.
- `just verify` runs the complete existing native product gate locally, with any failed command failing the recipe.
- `just verify-topology` builds the current checkout's release binary with `--locked`, starts unmodified minter and joiner CLIs in separate Docker network namespaces, and succeeds only after proving distinct non-loopback addresses, minter capability publication for its bridge address, secure readiness, bidirectional non-silent audio, successful process exit, owned-link cleanup, and test-resource cleanup.
- `just verify-all` runs `verify` and then `verify-topology` without changing either gate's semantics.
- The topology scenario is ignored by ordinary `cargo test`, gives peer execution a 15-second deadline, bounds Docker commands separately, does not silently skip unavailable Docker, never prints the capability, and removes capability files after every destructor-running exit path. The documented SIGINT exception uses uniquely named private local resources.
- Existing exact release E2E and focused tests remain green; the new scenario does not duplicate their detailed oracles.
- `tools/verify/` and all stopped verifier dependencies, generated files, and commands are absent.
- No GitHub workflow, hook, scheduler, or remote verification dependency is added.
- `docs/testing.md` documents every `Justfile` recipe, raw gate commands, prerequisites, manual invocation model, cleanup procedure, exact software claims, and optional physical LAN diagnostic.
- Both superseded automated-verification documents point to this spec and state that they are retained only as historical reference.

### Overall validation

Complete local gate:

```text
just verify-all
```

Expected: the native product gate passes on macOS, then both isolated Linux peers connect through the minter's non-loopback bridge endpoint, exchange non-silent audio, exit successfully within the bound, remove the owned link, and leave no test-owned containers, network, or peer directory.

Command-surface audit:

```text
just --list
just --dry-run -- run --help
just --dry-run test direct
```

Expected: all documented recipes are listed with descriptions, and variadic application/test arguments are forwarded only to their underlying Cargo commands.

Repository audit:

```text
test ! -e tools/verify
test ! -e .github/workflows/ci.yml
git diff --check
```

Expected: the stopped verifier and rejected hosted workflow are absent and changed files contain no whitespace errors.

### Task 1: Exclude the stopped verifier

**Changes** — Keep this fresh branch based on `main` at `f3371a5`, where the stopped implementation, `tools/verify/`, and its root `.dockerignore` are absent by construction. Preserve the stopped implementation only in the history of `automated-software-verification` at `2b55ae8`; do not introduce or delete its files on this branch.

**Tests** — No new behaviour is introduced. Run the product suite to prove the fresh branch remains green without the stopped verifier.

**Files** — Modify only this embedded Task 1 plan; add, modify, or delete no implementation files.

**Verification** — `test ! -e tools/verify && cargo test` — the stopped verifier is absent and the product suite remains green.

### Task 2: Prove the isolated-host happy path

**Changes** — Add the ignored root integration test, deterministic peer fixtures, minimal capability endpoint decoding, exact-URI/payload output redaction, coarse WAV non-silence inspection, the specified Docker and peer deadlines, and scoped cleanup. Create the invocation temporary root atomically with mode 0700, drain Docker output while commands run, and await both peers with one bounded multi-container `docker wait`. Add a small multi-stage Linux image recipe and minimal Docker build exclusions. Drive only the public secure headless CLI in two containers on one private bridge. Treat Linux `EINVAL` from a loopback-bound candidate socket sending to the peer bridge address as ignorable only for STUN or teardown sends, while retaining fatal handling for receive-side `EINVAL` and active non-STUN sends.

**Tests** (`tests/isolated_direct_link_e2e.rs`, pure helper tests plus ignored process/container E2E) — Red first on a valid capability that does not contain the inspected minter address and on silent or non-finite sink samples. Cover malformed capability shape without exposing its contents, distinct/non-loopback address validation, generic secret-free errors, private temporary-root permissions, and cleanup ownership-name validation. Extend the focused candidate-route policy regression to prove receive-side `Errno::INVAL` remains fatal while sends ignore it only for STUN or teardown and reject it for active non-STUN traffic. The ignored scenario then proves the complete acceptance path against real Docker containers. Do not mutation-test existing event or audio contracts.

**Files** — Create: `.dockerignore`, `tests/isolated_direct_link/Dockerfile`, `tests/isolated_direct_link_e2e.rs`. Modify: `src/net/direct/runtime.rs`.

**Verification** — `cargo test --test isolated_direct_link_e2e && cargo test --release --test isolated_direct_link_e2e -- --ignored --test-threads=1` — helper tests pass without Docker; the explicit scenario proves the isolated non-loopback call and cleans up its resources.

### Task 3: Add local project commands

**Changes** — Add the lean basic-development and verification recipe set under one root `Justfile`. Keep each recipe a transparent Cargo command or dependency composition, give every recipe a useful list description, make no recipe automatic, and add no install, environment-diagnosis, evidence, or remote-runner behaviour.

**Tests** (`Justfile`, command interface) — Red first with `just --list` finding no `Justfile`. After adding it, require the exact documented recipe set and descriptions, dry-run variadic forwarding for `run` and `test`, execute the non-interactive basic recipes, and run the complete composed gate. `run` itself is interactive/device-backed and is verified by dry-run command expansion rather than opening hardware during the task.

**Files** — Create: `Justfile`.

**Verification** — `just --list && just --dry-run -- run --help && just --dry-run test direct && just build && just fmt && just verify-all` — recipe discovery and argument forwarding are exact; basic build/format work; both local verification gates pass in composition.

### Task 4: Document local verification

**Changes** — Document every `Justfile` recipe and its raw command, the manual-only invocation model, macOS/Just/Docker prerequisites, failure expectations, topology claim, SIGINT residue inspection and cleanup, and optional status of physical LAN diagnostics. Replace the active manual-LAN release requirement without implying a remote or automatic gate.

**Tests** — Run every maintained local recipe and raw gate command documented in `docs/testing.md` verbatim. Dry-run the interactive `run` recipe. Audit, rather than execute, the optional two-host diagnostic's command construction. Audit the active guide for stale language that requires a physical LAN smoke, refers to `tools/verify`, or claims CI/merge enforcement.

**Files** — Modify: `docs/testing.md`.

**Verification** — `! rg -n 'tools/verify|required release smoke|GitHub Actions|required check' docs/testing.md && just --list && git diff --check` — the active guide describes every maintained local command and only the claims supplied by the manual gates.
