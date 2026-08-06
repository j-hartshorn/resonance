# Spec: Automated verification gate

## Context

Resonance already has strong deterministic and process-level verification. In particular, `tests/direct_link_e2e.rs` drives two release binaries through the public secure headless interface and verifies capability exchange, secure readiness, bidirectional spatial audio, bounded lifecycle, admission failures, redaction, and cleanup. Both processes run in one host network namespace, so the automated suite does not prove that production interface discovery publishes a reachable non-loopback address or that direct TCP/UDP works between isolated hosts.

`docs/testing.md` leaves that single topology claim to a manual two-host IPv4 LAN smoke. The previous automated-verification spec widened this gap into a general verification platform before delivering the scenario itself. Its stopped implementation built substantial environment certification, evidence, redaction, cleanup, and verifier-fault machinery while `run` still had no product oracle.

This replacement makes the existing product gate routine in GitHub Actions and adds only the missing topology check: two unmodified Linux release binaries in separate Docker network namespaces connect over a private bridge and exchange audio. It supersedes `docs/2026-08-03_automated-software-verification/spec.md` and its Phase 1 plan.

## Goals

- Run the existing native product gate on a standard GitHub-hosted macOS runner for every pull request and push to `main`.
- Replace the manual smoke's portable topology claim with one repeatable scenario using two release binaries in separate Linux network namespaces and non-loopback IPv4 addresses.
- Run the topology scenario after pushes to `main` and on manual workflow dispatch, while retaining an explicit local command.
- Keep the new test limited to evidence not already supplied by `tests/direct_link_e2e.rs`.
- Remove the stopped general-purpose verifier so the maintained verification surface stays small.

## Non-goals

- Building a verification framework, provider abstraction, scenario language, `doctor` command, evidence schema, result taxonomy, or artefact-retention system.
- Reimplementing the existing exact event, audio, lifecycle, admission, redaction, or failure oracles in a second crate.
- Certifying reproducible builds, dependency provenance, container hardening, CPU isolation, realtime performance, or zero overflow under CI contention.
- Adding controlled network faults, PTY-driven TUI tests, virtual audio devices, native macOS composition tests, or scheduled soak infrastructure.
- Proving Darwin interface discovery, physical LAN compatibility, arbitrary routers, firewalls, VPNs, Wi-Fi policies, NAT traversal, hardware behaviour, or subjective audio quality.
- Replacing human checks for real devices, arbitrary environments, or the spatial-perception experiment.

## Key discoveries

- The release process success test already verifies secure readiness, role seats, bidirectional spatial tones, final-tail delivery, zero overflows, bounded exit, and owned-link cleanup (`tests/direct_link_e2e.rs:182`).
- That test launches both binaries on the same host through the public secure headless CLI (`tests/direct_link_e2e.rs:316`).
- Headless production startup discovers real IPv4 interfaces before minting or joining; it does not accept injected test addresses (`src/main.rs:129`).
- Production discovery enumerates usable interfaces (`src/net/direct/runtime.rs:1271`), and capability publication retains only addresses for which both UDP and TCP binding succeed (`src/net/direct/runtime.rs:3141`).
- The active testing guide describes the physical two-host run as a directly reachable IPv4 LAN smoke and excludes NAT, relays, IPv6, Internet reachability, and arbitrary topology (`docs/testing.md:39`).
- The repository has no checked-in workflow under `.github/workflows/`; existing gates are documented commands rather than routine CI.
- The root package already depends on `base64` and `hound`, so the topology test can minimally decode capability endpoints and inspect WAV samples without a second crate (`Cargo.toml:8`, `Cargo.toml:16`).
- The stopped verifier's `run` path still reports that its product oracle is deferred after completing its adapter preflight (`tools/verify/src/main.rs:153`).
- Existing container research confirms that headless execution needs no audio device, while Linux compilation still needs CPAL's ALSA build dependencies (`docs/research/2026-07-20_containerised-network-testing.md:9`).

## Proposed approach

### Native product gate

Add one GitHub Actions workflow. Its required product job runs on a standard macOS runner for pull requests, pushes to `main`, and manual dispatches. It executes the established gate without changing its semantics:

```text
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --release --test direct_link_e2e -- --test-threads=1
cargo tree -e features -i str0m
```

The workflow references no repository or organisation secrets and uses no paid runner features. It grants the automatic `GITHUB_TOKEN` only `contents: read`, disables checkout credential persistence, and leaves every other token permission unset. Repository protection may mark the product job as a required check; the workflow itself remains useful without encoding repository settings in the codebase.

### Isolated-host topology scenario

Add one ignored root integration test, `tests/isolated_direct_link_e2e.rs`, and a small multi-stage Linux Dockerfile under `tests/isolated_direct_link/`. The image builds the current checkout with `cargo build --release --locked` and contains the unmodified `resonance` release binary plus only its required runtime libraries. The recipe records no package inventory or provenance evidence and makes no byte-reproducibility claim.

The test owns one private Docker bridge and two containers with unique names. Each container gets a separate network namespace, filesystem mount, and process lifecycle. The test generates deterministic mono WAV sources in separate peer directories, starts the minter through the public headless CLI, waits for capability publication, copies that exact capability into the joiner's separate directory, and starts the joiner through the same public CLI.

The scenario asserts only the new outside-in claim and a coarse end-to-end success signal:

- Docker inspection reports distinct, non-loopback bridge IPv4 addresses for the two containers.
- A minimal independent capability decoder finds an endpoint whose IP equals the minter's bridge address.
- Both event logs contain `peer_connected`.
- Both containers exit successfully within 15 seconds of starting the minter.
- Both output WAVs contain finite, non-silent peer audio.
- The minter removes its owned capability after clean exit.

The scenario does not repeat exact event ordering, seat assignment, spectral isolation, channel ratios, duration, tail, overflow, failure, or product-redaction assertions. Those remain owned by `tests/direct_link_e2e.rs` and focused product tests.

The test never includes the capability in an assertion message, command argument, retained log, or ordinary test output. It uses generic capability-parse failures, transfers the file through the mounted peer directories, and deletes transient copies with the test directory after success, ordinary failure, or panic unwind. Container stdout and stderr are reported on failure only after replacing the exact capability URI and encoded payload; existing product tests remain responsible for broader product-redaction behaviour.

A scoped cleanup guard removes the two containers, bridge, and peer directory after success, ordinary failure, or panic unwind. It uses one unique invocation prefix so interrupted local resources and files are identifiable and cannot be confused with unrelated resources. It does not add signal handling, panic injection, cleanup reconciliation, or exhaustive cleanup-failure tests. Rust's default SIGINT termination does not run destructors, so an interrupted local run may leave its uniquely named Docker resources and temporary peer directory, including the transient capability; the active testing guide gives the matching cleanup pattern. GitHub-hosted runners are ephemeral and retain none of those files after the job ends.

The 15-second call deadline starts immediately before the minter container starts and ends when both peer containers have exited; image build and topology setup are outside that realtime bound. The Docker image build has a 15-minute command bound, other Docker control and cleanup commands have a 30-second bound each, and the complete CI topology job has a 20-minute outer bound. These limits use one small child-process wait helper rather than a general command runner.

The explicit local command is:

```text
cargo test --release --test isolated_direct_link_e2e -- --ignored --test-threads=1
```

Docker absence or incompatibility is a clear test failure when this explicit command is invoked, never a passing skip. The ordinary `cargo test` gate does not invoke Docker because the scenario is ignored.

### CI cadence

The macOS product job runs for every pull request, push to `main`, and manual workflow dispatch. A separate Ubuntu topology job runs only after a push to `main` or manual workflow dispatch. It invokes the same ignored integration-test command used locally. This keeps routine review feedback native to the supported platform while catching topology drift after merge and providing an on-demand pre-release check. Because GitHub activates `workflow_dispatch` only for workflows present on the default branch, the pull request validates the macOS job; the first push to `main` validates both jobs, and manual dispatch is checked after that merge.

A Linux namespace pass replaces only the repeatable software-topology portion of the manual LAN smoke. A physical two-host run remains an optional environment diagnostic, not a release requirement and not evidence duplicated in CI.

## Key decisions & tradeoffs

- Use an ignored root integration test rather than `tools/verify`: keep orchestration beside the process E2E it widens and avoid a second verification product.
- Run the required product gate on macOS: exercise the supported native platform even though the topology adapter necessarily runs on Linux.
- Run topology on `main` and manual dispatch rather than every pull request: accept post-merge detection for the slower, infrastructure-sensitive claim while keeping PR feedback useful.
- Assert coarse non-silent peer audio rather than duplicate the exact audio oracle: prove the remote media path completed and leave audio quality to the existing release E2E.
- Parse only capability version, shape, and endpoint addresses: independently prove production publication selected the minter bridge address without deriving or retaining key material.
- Use ordinary Docker build inputs rather than immutable image and package attestation: test current behaviour, not supply-chain reproducibility.
- Keep basic scoped cleanup but reject a cleanup framework: handle expected test exits and make interruption leftovers obvious instead of testing every harness failure permutation.
- Delete the stopped verifier rather than salvage its modules: retain its platform discoveries in this spec, not its old requirements in code.
- Keep physical LAN execution optional: Linux namespaces prove non-loopback software routing, not arbitrary user environments or Darwin networking.

## Risks / unknowns

- Building Resonance and pacing realtime audio inside a hosted Linux runner may be slower or noisier than local execution. The topology oracle deliberately avoids overflow and exact timing assertions, but the process still has bounded lifecycle requirements.
- The Docker image depends on network access for Rust, Debian, crates.io, and the pinned Git dependency during a cold build. CI caching may improve duration later only if measured build time justifies it.
- GitHub-hosted runner image changes may break native dependencies or Docker behaviour. A visible failed job is preferable to an environment-unavailable pass; diagnosis remains ordinary command output.
- The topology job detects a regression after merge rather than blocking the pull request that introduced it. It can be promoted to the PR gate later if duration and stability prove acceptable.
- A Linux bridge cannot prove macOS interface discovery or physical network policy. The native product gate and optional real-environment diagnostic retain those separate claims.
- Local interruption can leave uniquely named Docker resources and a temporary peer directory containing the transient capability because the minimal test does not install signal handlers. The active guide documents removal; this remains an accepted tradeoff unless it becomes a recurring problem.

## Dependencies

- Existing public headless interface and process oracle: `tests/direct_link_e2e.rs` and `docs/testing.md`.
- Existing production discovery and paired socket binding: `src/main.rs` and `src/net/direct/runtime.rs`.
- Existing container feasibility findings: `docs/research/2026-07-20_containerised-network-testing.md`.
- A Docker-compatible daemon for the explicit local topology command.
- Standard GitHub-hosted macOS and Ubuntu runners. Public-repository usage requires no paid runner plan.
- Existing root dependencies `base64` and `hound`; no new Rust dependency is expected.

## Plan

### Acceptance criteria

- Pull requests, pushes to `main`, and manual workflow dispatch run the complete existing product gate on a standard GitHub-hosted macOS runner, with any failed command failing the job.
- Pushes to `main` and manual workflow dispatch run the isolated-host scenario on a standard GitHub-hosted Ubuntu runner.
- The explicit local topology command builds the current checkout's release binary with `--locked`, starts unmodified minter and joiner CLIs in separate Docker network namespaces, and exits successfully only after proving distinct non-loopback addresses, minter capability publication for its bridge address, secure readiness, bidirectional non-silent audio, successful process exit, owned-link cleanup, and test-resource cleanup.
- The topology scenario is ignored by ordinary `cargo test`, gives peer execution a 15-second deadline, bounds Docker commands and the CI job separately, does not silently skip unavailable Docker, never prints the capability, and removes capability files after every destructor-running exit path. The documented SIGINT exception uses uniquely named local resources.
- Existing exact release E2E and focused tests remain unchanged and green; the new scenario does not duplicate their detailed oracles.
- `tools/verify/` and all stopped verifier dependencies, generated files, and commands are absent.
- `docs/testing.md` names the macOS product job and Linux topology scenario as the automated software gate, limits the Linux claim accurately, and makes physical LAN execution optional.
- Both superseded automated-verification documents point to this spec and state that they are retained only as historical reference.

### Overall validation

Native product gate:

```text
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --release --test direct_link_e2e -- --test-threads=1
cargo tree -e features -i str0m
```

Expected: formatting, lint, deterministic tests, release process E2E, and the selected `str0m` feature profile all pass on macOS.

Isolated-host gate:

```text
cargo test --release --test isolated_direct_link_e2e -- --ignored --test-threads=1
```

Expected: the Linux image builds from the current lockfile; both isolated peers connect through the minter's non-loopback bridge endpoint, exchange non-silent audio, exit successfully within the bound, remove the owned link, and leave no test-owned containers or network.

Repository audit:

```text
test ! -e tools/verify
git diff --check
```

Expected: the stopped verifier is absent and changed files contain no whitespace errors.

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

### Task 3: Run the gates in GitHub Actions

**Changes** — Add one workflow with a macOS product job for pull requests, pushes to `main`, and manual dispatch, plus an Ubuntu topology job for pushes to `main` and manual dispatch. Use standard hosted runners, set a 20-minute topology-job limit, grant the automatic token only `contents: read`, disable checkout credential persistence, reference no repository or organisation secrets, and run the exact commands in Overall validation. Keep dependency or build caching out until measured CI duration justifies it.

**Tests** — No product test logic belongs in workflow YAML. On the branch, require the macOS job to pass for the pull request. After merge, require the push to `main` to run and pass both jobs, then manually dispatch the now-default-branch workflow and require both jobs to pass again. Confirm a deliberately failing pull-request run is reported as failed before restoring it; inspect the workflow to confirm that no named secret is referenced and only read-only contents permission is granted.

**Files** — Create: `.github/workflows/ci.yml`.

**Verification** — Run the native and isolated-host commands from Overall validation locally; observe a successful macOS pull-request job; after merge, observe both jobs on the push to `main`, then one successful manual dispatch — the event filters select the intended jobs, the new workflow is dispatchable from the default branch, and failures remain visible.

### Task 4: Document the automated gate

**Changes** — Replace the active manual-LAN release requirement with the macOS product gate plus Linux isolated-host command. State the exact claim each supplies, the CI cadence, local Docker prerequisite, failure expectations, and optional status of physical LAN diagnostics. Do not rewrite historical secure-link specs.

**Tests** — Run every command documented in `docs/testing.md` verbatim. Audit the active guide for stale language that requires a physical LAN smoke or refers to `tools/verify`.

**Files** — Modify: `docs/testing.md`.

**Verification** — `! rg -n 'tools/verify|required release smoke' docs/testing.md && git diff --check` — the active guide describes only the maintained gates and the documentation diff is clean.
