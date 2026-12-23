# Resonance - E2E Testing Approach

How we verify the app end to end. This sits on top of, not instead of, unit tests and tests at the seams of deep modules. Those cover internals; this document covers behaviour through supported frontends.

## The three seams

1. **Offline audio renderer.** `resonance --input-file FILE... --render-to OUTPUT` drives the production spatial renderer at 48 kHz, faster than real time and without audio hardware. `tests/cli.rs` verifies the binary frontend with time-separated noise voices rendered through the real BRIRs: output must be right-dominant and then left-dominant by per-window channel energy, stay inside the peak ceiling, and have the exact padded length. Decode and output failures, multi-input ordering, and render modes are covered at the renderer and CLI seams. The echo path is composed in process: an app-level test feeds rendered playback back as delayed microphone echo through `App::frame` and asserts attenuation.
2. **Secure direct headless mode.** `resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE) [--reply FILE [--stun HOST:PORT]]` exchanges a file capability, authenticates signalling, establishes DTLS-SRTP, and carries Opus audio without the TUI or audio hardware. The source is a mono WAV paced in real time at its native rate. The optional sink is a 48 kHz stereo WAV containing exactly what the output device would have received, including leading silence. This remains a concrete test frontend rather than a general source/sink trait pair.
3. **Structured event log.** JSON-lines via `--events` records `link_minted`, `seat_assigned`, `peer_connected`, `peer_lost`, `peer_muted`, and per-second `stats`, each with integer milliseconds since process start. `seat_assigned` is emitted immediately before `peer_connected`, with minter seat `0` and joiner seat `1`. Stats contain monotonic underrun, outbound-overflow, playout-overflow, receive-error, send-failure, and concealed-frame counters, plus the current `playout_delay_ms` that received audio waits before the output device. A rising `concealed` means 10 ms frames were invented because packets were lost, late, or not sent, so it also rises briefly at each mute. A failed send is a lost packet, so `send_failures` can rise while a call continues. Capabilities and signalling secrets never enter events or diagnostics.

## Local commands and gates

Every command is manually invoked. Nothing schedules these commands, merge and release operations do not enforce them, and no remote status is published. The recommended complete local command before a merge or release is `just verify-all`; run `just verify` frequently and `just verify-topology` separately when the topology claim matters.

The supported native gate runs on macOS with Rust 1.91 or newer, Cargo, rustfmt, Clippy, CMake, and a system C compiler such as the Xcode Command Line Tools. The `Justfile` requires Just 1.52 or newer because it uses `default-list`; all raw Cargo commands below remain available without Just. A cold native build needs network access for registry and Git dependencies. The topology gate additionally needs the Docker CLI, a reachable Docker-compatible daemon, and network access for a cold image build.

| Recipe | Underlying command or sequence | Behaviour |
| --- | --- | --- |
| `just` / `just --list` | Just's built-in recipe listing | Lists every recipe and description without running one or writing files. |
| `just build` | `cargo build` | Builds the debug binary and may update Cargo artefacts under `target/`. |
| `just run *args` | `cargo run -- "$@"` | Builds if needed, then runs the application; Cargo artefacts and application-requested outputs may be written. |
| `just fmt` | `cargo fmt` | Rewrites Rust sources in place. |
| `just fmt-check` | `cargo fmt --check` | Checks Rust formatting without rewriting sources. |
| `just lint` | `cargo clippy --all-targets --all-features -- -D warnings` | Checks all targets and features, denies warnings, and may update Cargo artefacts. |
| `just test *args` | `cargo test "$@"` | Runs ordinary tests with optional Cargo test arguments and may update Cargo artefacts. |
| `just test-direct` | `cargo test --release --test direct_link_e2e -- --test-threads=1` | Runs the serial release direct-link process E2E and may update Cargo artefacts. |
| `just verify` | The native gate below | Checks formatting, lint, ordinary tests, and the release process E2E, then prints the `str0m` feature tree for manual audit. |
| `just verify-topology` | The raw topology command below | Builds and checks the isolated Linux topology; it creates scoped Docker and temporary resources, explicitly attempts cleanup on normal success or failure, fails on cleanup errors, and may leave the built image as cache. |
| `just verify-all` | `just verify`, then `just verify-topology` | Runs the native and topology gates in order. |

Recipe arguments retain the underlying Cargo boundaries. For option-like application arguments, put Just's global separator before the recipe, as in `just -- run --headless ...`; the recipe supplies Cargo's separator before those application arguments. Test filters are forwarded before Cargo's test-harness separator; when harness options are needed, use the shape `just -- test FILTER -- HARNESS_ARGS...`. Inspect the run expansion without opening devices with:

```bash
just --dry-run -- run --help
```

`just fmt` is the source-writing recipe. The check and gate recipes do not intentionally rewrite tracked sources, although Cargo may update `target/`, the application may write explicitly requested output, and the topology gate creates its scoped resources. Any failed underlying command fails its recipe immediately; a composed gate does not continue to later recipes after failure.

The raw native gate is:

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --release --test direct_link_e2e -- --test-threads=1
cargo tree -e features -i str0m
```

The raw topology gate is:

```bash
cargo test --release --test isolated_direct_link_e2e -- --ignored --test-threads=1
```

`just verify-all` is those two blocks in order. The final native command is a manual feature-tree audit, not an automated assertion; its expected selection is `str0m feature "aws-lc-rs"`. Explicitly running the raw topology command or `just verify-topology` fails visibly if Docker is absent or incompatible. Ordinary `cargo test` and `just test` skip the ignored topology scenario.

## Secure direct-link process E2E

`tests/direct_link_e2e.rs` drives the public binary through capability files. The release audio scenario verifies:

- a mode-`0600` capability publication and minter-only cleanup;
- fixed authenticated role seats `0` and `1`, announced before connection;
- bidirectional two-tone isolation and the expected 0° BRIR output;
- the non-frame-aligned final source tail;
- exact sink duration, zero overflows, and bounded clean shutdown.

The real-time audio scenario is ignored in debug builds because an unoptimised reference libopus build is not stable under its pacing budget. Run it with:

```bash
cargo test --release --test direct_link_e2e -- --test-threads=1
```

The failure scenario uses independent processes plus a minimal test-side RSB1 client:

- a capability with a tampered secret exits `1` without readiness events or non-silent playout, while the minter remains usable;
- an authenticated holder sends `Hello`, verifies `Ready`, and withholds `Offer`; another process receives the typed provisional-busy diagnostic and exits `1`;
- dropping that holder reopens admission and a replacement process reaches secure readiness;
- while that pair is connected, a third process receives the typed full diagnostic and exits `1`;
- after the minter exits and removes only its owned publication, a copied stale capability exits `1` within the bootstrap bound.

Every pre-readiness failure checks that no seat or peer is announced and no non-silent samples are rendered. Every child has a deadline and is reaped. Full capability URIs, Base64url secrets, and hexadecimal secrets are excluded from stdout, stderr, and events.

Production discovery advertises up to eight usable IPv4 host addresses, with the default route first and loopback only when there is nothing else. The runtime binds a distinct TCP/UDP pair per address, omits an address if either bind fails, and fails setup if none remain. SDP carries every retained host candidate, and the selected transmit source determines the exact socket. This supports loopback and directly reachable LAN routes without wildcard-source ambiguity.

## Isolated-host topology E2E

`tests/isolated_direct_link_e2e.rs` builds the current release checkout with `--locked` in Linux, then runs the unmodified headless binary in two separate network namespaces on one private Docker bridge. It verifies distinct non-loopback IPv4 addresses, independently matches the minter's capability endpoint to its bridge address, observes `peer_connected` for both peers, requires bounded clean exits and finite non-silent WAVs in both directions, and cleans the owned link plus test containers, network, and temporary directory.

The image build is bounded to 15 minutes and each other Docker control or cleanup command to 30 seconds. Each call's deadline is its source length plus 10 seconds. It starts immediately before the minter container starts and ends after both peer containers exit; image build and topology setup are outside that call bound.

Two outage scenarios interrupt the joiner's network for three seconds mid-call, once by taking its interface down and once by dropping its UDP with `iptables`. Each requires media sends to have failed, both peers to exit cleanly, and both to hear the other again in the last three seconds. The image therefore carries `iproute2` and `iptables`, and the joiner container runs with `NET_ADMIN`.

Another scenario sends the joiner's voice through 5% loss and an uneven 40 ± 15 ms delay using `netem`. No more than 2% of what the minter hears may drop out; the first version of the direct link lost 24%.

### Two homes behind routers

`tests/isolated_direct_link/homes.rs` proves joining by reply code. One privileged container runs `homes.sh`, which builds two homes in network namespaces, each behind its own router, with coturn as the public address server. Routers drop unsolicited traffic, silently discard private addresses, and forget UDP state after 30 seconds. The test carries the link and reply code between the homes as a person would. The scenarios are:

- two friendly routers connect with one pasted code, and both sides hear each other;
- a code pasted after 60 seconds connects through two layers of router, with both router mappings still alive and an unrefreshed one gone;
- a strict router on one or both sides makes the attempt fail after 10 seconds, with the link still listening;
- a call resumes after the guest is offline for 60 seconds, with nothing copied again;
- the full app, run for both people in scripted terminals with a silent sound card, goes from link to reply code to call, refuses a wrong code, passes on mute, shows an interruption and recovery, gives the guest a new code when their public address changes, and quits cleanly.

Every scenario first proves that neither home can reach the other directly, and last that no code or key reached a log. "Strict" means the router picks a new public port for each destination. These fixtures do not claim to cover every real router.

This layer deliberately does not claim detailed audio, event ordering, timing, admission, redaction, arbitrary physical networks, or general Internet behaviour. Those detailed product contracts remain with `tests/direct_link_e2e.rs` and focused tests; the optional physical-LAN diagnostic below examines the user's actual environment.

Normal success and failure paths explicitly attempt all scoped cleanup before returning. Cleanup errors fail the gate while preserving any scenario error. Panic unwind runs best-effort fallback cleanup only. SIGINT terminates the Rust test process without running destructors, so an interrupted run can leave resources named with the reserved `resonance-isolated-direct-link-*` prefix. Private temporary directories can contain a transient capability. Inspect only matching test containers and networks:

```bash
docker container ls --all --format '{{.Names}}' |
while IFS= read -r name; do
  case "$name" in
    resonance-isolated-direct-link-*-minter|resonance-isolated-direct-link-*-joiner) printf '%s\n' "$name" ;;
  esac
done
docker network ls --format '{{.Name}}' |
while IFS= read -r name; do
  case "$name" in
    resonance-isolated-direct-link-*-network) printf '%s\n' "$name" ;;
  esac
done
```

Remove only those matching containers and networks with:

```bash
docker container ls --all --format '{{.Names}}' |
while IFS= read -r name; do
  case "$name" in
    resonance-isolated-direct-link-*-minter|resonance-isolated-direct-link-*-joiner) docker container rm --force "$name" ;;
  esac
done
docker network ls --format '{{.Name}}' |
while IFS= read -r name; do
  case "$name" in
    resonance-isolated-direct-link-*-network) docker network rm "$name" ;;
  esac
done
```

Inspect matching direct children of the temporary root with:

```bash
for path in "${TMPDIR:-/tmp}"/resonance-isolated-direct-link-*; do
  [ -d "$path" ] || continue
  printf '%s\n' "$path"
done
```

Remove only those matching direct children with:

```bash
for path in "${TMPDIR:-/tmp}"/resonance-isolated-direct-link-*; do
  [ -d "$path" ] || continue
  rm -rf "$path"
done
```

The `resonance-isolated-direct-link-e2e` image may remain as normal Docker build cache.

## Joining over the internet

Add `--reply FILE` on both hosts when they cannot reach each other directly. If no endpoint in the link answers, the joiner writes a reply code to its file and waits up to 10 minutes. Copy that file to the minter's `--reply` path and the call connects. `--reply` makes each side ask a public STUN server for its own public address: Cloudflare and Google by default, or the one given by `--stun`. Headless runs without `--reply` contact no outside server. The app always looks up its public address when it prepares a link or a reply code, but not when a guest connects directly.

## Optional physical-LAN diagnostic

This two-host procedure tests the user's physical network environment. It is not a release requirement; the local Docker scenario supplies the repeatable software-topology claim. After `cargo build --release`, use valid mono WAV files on two hosts:

```bash
# Host A
target/release/resonance --headless --source "$SOURCE_A" --sink /tmp/a-out.wav \
  --events /tmp/a-events.jsonl --mint-link /tmp/resonance-link

# Copy /tmp/resonance-link to Host B, then on Host B:
target/release/resonance --headless --source "$SOURCE_B" --sink /tmp/b-out.wav \
  --events /tmp/b-events.jsonl --join-link /tmp/resonance-link
```

Both processes should emit `peer_connected`, produce non-silent spatial output, exit `0`, and leave no minter-owned link file. This diagnostic covers directly reachable IPv4 LAN host candidates only. There is no STUN, TURN, NAT traversal, relay, IPv6, Internet-reachability, or arbitrary-topology claim; host firewalls must permit the ephemeral direct TCP and UDP traffic.

## Current test layers

1. **In-process deterministic tests.** Audio renderer, codec, resampling, convolution, capability, bootstrap, SDP, WebRTC engine, direct worker, recovery policy, application controller, widgets, and snapshots run without external peers or audio hardware. Controlled clocks and deterministic jitter samples pin timing policy; real loopback socket tests cover the direct runtime where the socket boundary matters.
2. **Process-level E2E.** `tests/cli.rs` verifies the offline binary frontend. `tests/direct_link_e2e.rs` verifies secure capability exchange, process lifecycle, admission failures, redaction, encrypted direct audio, event ordering, and rendered output through real loopback TCP/UDP.
3. **Isolated-host topology E2E.** `tests/isolated_direct_link_e2e.rs` verifies the coarse non-loopback Linux bridge claim across separate Docker network namespaces without duplicating the detailed process oracle.
4. **Degraded-network tests.** Controlled latency, jitter, and loss are deferred. The intended harness is macOS dummynet or Linux `tc netem`; current automated coverage does not claim those conditions.
5. **Humans and real devices.** The optional physical-LAN diagnostic, wired-headphone listening, the spatial/centred toggle, and long-running live-device checks cover hardware, perceived quality, and network environments that deterministic tests cannot.
