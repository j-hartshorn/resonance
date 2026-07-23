//! Layer-2 E2E for headless mode (docs/testing.md): real binaries over UDP
//! loopback, no audio hardware. Everything the crate would export (WAV IO,
//! JSONL parsing, Goertzel, protocol bytes) is re-derived here on purpose - the
//! package has no lib target, so this doubles as an independent wire-contract check.

use std::io::Read;
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread::sleep;
use std::time::{Duration, Instant};

const RATE: u32 = 48_000;
const WINDOW: usize = 4_800; // 100 ms at 48 kHz
const GUARD: usize = 24_000; // 500 ms at 48 kHz
const WINDOWS: usize = 20; // min(3 s, 4 s) - 2 x 500 ms guard = 2.0 s

// --- Measured BRIR responses and tone thresholds (provenance) --------------
//
// Frequency responses of the vendored BRIRs (assets/brir/M+000.wav, M+060.wav, M-060.wav;
// revision pinned by the per-WAV SHA-256 hashes and upstream commit in assets/brir/NOTICE),
// unit-energy-normalised as production does (sum of squares over both channels = 1), at
// 48 kHz. Method (all constants below): full-length complex DFT of each channel,
// |H_ch(f)|^2 = |sum_n x_ch[n] e^{-j 2pi f n / 48000}|^2. Independently re-measured at
// implementation time; the assets are fixed files, so these are deterministic.
//
//   M+000.wav (0deg)   @  440 Hz: |H_L|^2 = 0.3072, |H_R|^2 = 0.6260
//   M+000.wav (0deg)   @ 1000 Hz: |H_L|^2 = 1.2887, |H_R|^2 = 2.3655
//   M+060.wav (L60deg) @ 1880 Hz: |H_L|^2 = 1.6673, |H_R|^2 = 0.0600  near(L)/far(R) = 27.8
//   M-060.wav (R60deg) @ 2250 Hz: |H_R|^2 = 1.2535, |H_L|^2 = 0.1227  near(R)/far(L) = 10.2
//
// The seat run's fixture frequencies (1880/2250 Hz) are chosen for robust, +/-20 Hz-stable
// lateral contrast with integer cycles per 100 ms window; 440/1000 Hz show no reliable
// head-shadow dominance at a single tone (the spec's single-tone colouration risk).

// Near-ear dominance for the lateral seat run: the measured near/far ratio with a 4x margin
// (rounded down). The ratio is common-mode-stable across windows, so the /4 margin holds tightly.
const K_A: f64 = 6.9; // L60deg @ 1880 Hz: 27.8 / 4
const K_B: f64 = 2.5; // R60deg @ 2250 Hz: 10.2 / 4

const SEAT_A_NEAR_SQ: f64 = 1.6673; // |H_L(L60deg, 1880)|^2
const SEAT_B_NEAR_SQ: f64 = 1.2535; // |H_R(R60deg, 2250)|^2
const DEFAULT_NEAR_SQ_1000: f64 = 1.2887; // |H_L(0deg, 1000)|^2 (sink A; only the left channel is analysed)
const DEFAULT_NEAR_SQ_440: f64 = 0.3072; // |H_L(0deg, 440)|^2 (sink B)

// Absolute floor = FLOOR_COEFF * |H_near|^2 * fixture per-window band energy: an anti-silence
// anchor a genuinely-quiet peer cannot clear. 1% of the measured per-channel response, replacing
// the old flat 1%-of-fixture floor - now it tracks each seat/frequency's |H|^2 rather than
// assuming a uniform level.
//
// DEVIATION from the brief's 0.25: a single-bin Goertzel window captures only ~0.1-0.5x of
// |H_near|^2 * fixture because real-time clock/resample drift spreads the received tone across
// ~3 DFT bins (the peak wanders 1870<->1880 Hz window to window; measured), and the low-tail
// windows are absolute underrun dropouts that do not scale with |H|^2. A floor at 0.25 fails
// every channel (default 11-15/20, seat 14-15/20); even 0.02 tail-flakes on default sink A under
// full-suite load. The dominance claim is carried by the near/far ratio (seat run) and the >=10x
// own-tone check (default run) - both common-mode-robust; this floor only has to defeat silence.
//
// Post-codec remeasurement (2026-07-23): three runs using the same 20 Goertzel windows through
// the v3 Opus wire (VOIP, 40 kbps, 10 ms). Minimum peer-energy/floor margins were 1.62x/0.65x
// (default sinks A/B) and 0.17x/2.89x (seat sinks A/B); sub-1x values were isolated realtime
// dropout windows absorbed by the 18/20 rule. Own-tone-below-floor margins were 86.6x/72.5x.
// Minimum seat near/far ratios were 23.37x/9.89x, retaining approximately 4x over K_A/K_B.
// The fixed-file BRIR DFTs are codec-independent; no threshold changed.
//
// Dropout-rate classification (2026-07-23): the seat run twice failed at 17/20 on sink B during
// codec-era verification (floor sub-check, not the near/far ratio). Matched experiment on this
// machine: pre-codec baseline (3004bd0) 10/10 green; codec branch with the dev-profile Debug C
// build of libopus 9/10 (one 17/20); with opusic-sys built at opt-level 3 under the dev profile
// (Cargo.toml [profile.dev.package.opusic-sys]) 15/15 green. Unoptimised libopus starved
// realtime pacing under test load; release builds were never affected.
const FLOOR_COEFF: f64 = 0.01;

#[derive(Clone, Copy)]
enum Ear {
    Left,
    Right,
}

#[test]
fn audio_datagram_size_check_rejects_v3_pcm_sized_payload() {
    let mut old_v3_audio = vec![0; 1_942];
    old_v3_audio[0] = 3;
    old_v3_audio[1] = 1;
    let result = std::panic::catch_unwind(|| assert_audio_datagrams_fit(&[old_v3_audio]));

    assert!(result.is_err(), "1,942-byte audio datagram was accepted");
}

fn assert_audio_datagrams_fit(datagrams: &[Vec<u8>]) {
    let mut audio_seen = false;
    for datagram in datagrams
        .iter()
        .filter(|datagram| datagram.get(1) == Some(&1))
    {
        audio_seen = true;
        assert!(
            datagram.len() <= 300,
            "audio datagram was {} bytes, exceeding 300 bytes",
            datagram.len()
        );
    }
    assert!(audio_seen, "no audio datagrams received");
}

#[test]
fn two_instances_exchange_tones() {
    let _realtime = realtime_lock();
    let dir = TempDir::new("exchange");
    let fixture_a = dir.file("a_440.wav");
    let fixture_b = dir.file("b_1000.wav");
    write_tone_wav(&fixture_a, 440.0, 3.0);
    write_tone_wav(&fixture_b, 1000.0, 4.0);

    let deadline = Instant::now() + Duration::from_secs(30);
    let out = with_retries(|attempt| {
        run_exchange_attempt(deadline, &dir, attempt, &fixture_a, &fixture_b, None, None)
    });

    let log_a = parse_log(&read_to_string(&out.events_a));
    let log_b = parse_log(&read_to_string(&out.events_b));
    for log in [&log_a, &log_b] {
        assert_log_common(log);
        assert_stats_cadence(log);
    }

    // Sink A holds only peer B's 1 kHz tone; sink B mirrored. Own tone is absent
    // by construction, so the peer fixture supplies the floor. Default seats (0/1)
    // render at 0deg, so the received level tracks the 0deg IR's left-channel response.
    analyse_sink(
        &out.sink_a,
        connected_t(&log_a),
        1000.0,
        440.0,
        &fixture_b,
        DEFAULT_NEAR_SQ_1000,
        "sink A",
    );
    analyse_sink(
        &out.sink_b,
        connected_t(&log_b),
        440.0,
        1000.0,
        &fixture_a,
        DEFAULT_NEAR_SQ_440,
        "sink B",
    );
}

#[test]
fn two_instances_seat_asymmetry_shows_opposite_near_ears() {
    let _realtime = realtime_lock();
    let dir = TempDir::new("seat");
    let fixture_a = dir.file("a_2250.wav");
    let fixture_b = dir.file("b_1880.wav");
    write_tone_wav(&fixture_a, 2250.0, 3.0);
    write_tone_wav(&fixture_b, 1880.0, 4.0);

    let deadline = Instant::now() + Duration::from_secs(30);
    let out = with_retries(|attempt| {
        run_exchange_attempt(
            deadline,
            &dir,
            attempt,
            &fixture_a,
            &fixture_b,
            Some(0),
            Some(2),
        )
    });

    let log_a = parse_log(&read_to_string(&out.events_a));
    let log_b = parse_log(&read_to_string(&out.events_b));
    for log in [&log_a, &log_b] {
        assert_log_common(log);
        assert_stats_cadence(log);
    }

    // A (seat 0) hears B (seat 2) at L60deg -> near ear LEFT in sink A; B hears A at
    // R60deg -> near ear RIGHT in sink B. The opposite handedness is reciprocity asserted
    // from outside: flag -> ping -> geometry -> convolution -> sink, both directions.
    analyse_seat_sink(
        &out.sink_a,
        connected_t(&log_a),
        1880.0,
        Ear::Left,
        K_A,
        SEAT_A_NEAR_SQ,
        &fixture_b,
        "sink A",
    );
    analyse_seat_sink(
        &out.sink_b,
        connected_t(&log_b),
        2250.0,
        Ear::Right,
        K_B,
        SEAT_B_NEAR_SQ,
        &fixture_a,
        "sink B",
    );
}

#[test]
fn scripted_peer_sees_mute_transitions_and_clean_exit() {
    let _realtime = realtime_lock();
    let dir = TempDir::new("scripted");
    let fixture = dir.file("tone_440.wav");
    write_tone_wav(&fixture, 440.0, 1.0);

    // The test poses as the peer: the OS picks S's port, so it never collides.
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind test peer socket");
    let s_addr = socket.local_addr().expect("test peer local addr");

    let deadline = Instant::now() + Duration::from_secs(30);
    let (events, datagrams) = with_retries(|attempt| {
        run_scripted_attempt(deadline, &dir, attempt, &socket, s_addr, &fixture)
    });
    assert_audio_datagrams_fit(&datagrams);

    let events = String::from_utf8(events).expect("event log is utf-8");
    let log = parse_log(&events);
    assert_log_common(&log);

    let muted: Vec<bool> = log.iter().filter_map(|line| line.muted).collect();
    assert_eq!(muted, vec![true, false], "peer_muted transitions in order");

    let connected = log
        .iter()
        .position(|l| l.event == "peer_connected")
        .unwrap();
    let lost = log.iter().position(|l| l.event == "peer_lost").unwrap();
    let muted_true = log.iter().position(|l| l.muted == Some(true)).unwrap();
    let muted_false = log.iter().position(|l| l.muted == Some(false)).unwrap();
    assert!(
        connected < muted_true && muted_true < muted_false && muted_false < lost,
        "both mute transitions must sit between peer_connected and peer_lost",
    );
}

#[test]
fn stalled_peer_exit_after_gone() {
    let _realtime = realtime_lock();
    let dir = TempDir::new("stalled");
    let fixture = dir.file("tone_440.wav");
    // ~1 s source: EOF stops sending well before the peer's silence marks it gone, so
    // the exit must key off the peer going gone, not source exhaustion.
    write_tone_wav(&fixture, 440.0, 1.0);

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind test peer socket");
    let s_addr = socket.local_addr().expect("test peer local addr");

    let deadline = Instant::now() + Duration::from_secs(30);
    let events = with_retries(|attempt| {
        run_stalled_attempt(deadline, &dir, attempt, &socket, s_addr, &fixture)
    });

    let events = String::from_utf8(events).expect("event log is utf-8");
    let log = parse_log(&events);
    assert!(!log.is_empty(), "event log is empty");
    for pair in log.windows(2) {
        assert!(
            pair[1].t >= pair[0].t,
            "t must be non-decreasing: {} then {}",
            pair[0].t,
            pair[1].t
        );
    }
    assert!(
        log.iter().filter(|l| l.event == "peer_connected").count() >= 1,
        "at least one peer_connected"
    );
    assert_eq!(
        log.iter().filter(|l| l.event == "peer_lost").count(),
        1,
        "exactly one peer_lost after the peer goes silent"
    );
}

// A v2 peer sends this many datagrams before the real v3 pings arrive; each must
// fail to decode (raising malformed) without ever connecting.
const V2_DATAGRAMS: u64 = 5;

#[test]
fn mixed_version_peer_never_connects_while_malformed_rises() {
    let _realtime = realtime_lock();
    let dir = TempDir::new("mixed_version");
    let fixture = dir.file("tone_440.wav");
    write_tone_wav(&fixture, 440.0, 1.0);

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind test peer socket");
    let s_addr = socket.local_addr().expect("test peer local addr");

    let deadline = Instant::now() + Duration::from_secs(30);
    let events = with_retries(|attempt| {
        run_mixed_version_attempt(deadline, &dir, attempt, &socket, s_addr, &fixture)
    });

    let events = String::from_utf8(events).expect("event log is utf-8");
    let log = parse_log(&events);
    assert_log_common(&log);

    let connected = log
        .iter()
        .position(|l| l.event == "peer_connected")
        .expect("peer_connected present");

    // Every v2 datagram is from the peer address and fails to decode, so malformed
    // reaches V2_DATAGRAMS on a stats line emitted before the v3 pings connect.
    let malformed_before: Vec<u64> = log[..connected]
        .iter()
        .filter_map(|l| l.counters.map(|c| c[3]))
        .collect();
    assert!(
        malformed_before.iter().any(|&m| m >= V2_DATAGRAMS),
        "a pre-connect stats line records malformed >= {V2_DATAGRAMS}: {malformed_before:?}"
    );

    let first_malformed = log
        .iter()
        .position(|l| l.counters.is_some_and(|c| c[3] > 0))
        .expect("a stats line records malformed traffic");
    assert!(
        first_malformed < connected,
        "malformed rises before the peer connects: malformed@{first_malformed} connected@{connected}"
    );
}

const COLLISION_SEAT: u8 = 3;

#[test]
fn seat_collision_loser_exits_with_the_documented_message() {
    let _realtime = realtime_lock();
    let dir = TempDir::new("collision");
    let fixture = dir.file("tone_440.wav");
    write_tone_wav(&fixture, 440.0, 1.0);

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind test peer socket");
    let s_addr = socket.local_addr().expect("test peer local addr");

    let deadline = Instant::now() + Duration::from_secs(30);
    let outcome = with_retries(|attempt| {
        run_collision_attempt(deadline, &dir, attempt, &socket, s_addr, &fixture)
    });

    assert_eq!(
        outcome.code,
        Some(1),
        "the ordering-key loser exits with code 1"
    );
    let line = format!(
        "Seat {COLLISION_SEAT} is already claimed by the peer. Choose a different --seat, or omit it to take a default seat.\n"
    );
    assert_eq!(
        outcome.stderr, line,
        "stderr is exactly the documented seat-conflict line"
    );
}

// --- Attempt drivers (spawn, deadline, bind-failure retry) -----------------

struct ExchangeOutputs {
    sink_a: PathBuf,
    sink_b: PathBuf,
    events_a: PathBuf,
    events_b: PathBuf,
}

/// Runs both binaries once. `Some` on a clean pair exit, `None` on a bind
/// failure (caller retries with fresh ports); any other failure panics.
fn run_exchange_attempt(
    deadline: Instant,
    dir: &TempDir,
    attempt: u32,
    fixture_a: &Path,
    fixture_b: &Path,
    seat_a: Option<u8>,
    seat_b: Option<u8>,
) -> Option<ExchangeOutputs> {
    let (port_a, port_b) = free_ports();
    let out = ExchangeOutputs {
        sink_a: dir.file(&format!("sink_a_{attempt}.wav")),
        sink_b: dir.file(&format!("sink_b_{attempt}.wav")),
        events_a: dir.file(&format!("events_a_{attempt}.jsonl")),
        events_b: dir.file(&format!("events_b_{attempt}.jsonl")),
    };
    let mut a = spawn_instance_seat(
        port_a,
        peer(port_b),
        fixture_a,
        Some(&out.sink_a),
        &out.events_a,
        seat_a,
    );
    let mut b = spawn_instance_seat(
        port_b,
        peer(port_a),
        fixture_b,
        Some(&out.sink_b),
        &out.events_b,
        seat_b,
    );

    loop {
        let status_a = a.try_wait().expect("try_wait a");
        let status_b = b.try_wait().expect("try_wait b");
        match (status_a, status_b) {
            (Some(sa), Some(sb)) => {
                if sa.success() && sb.success() {
                    return Some(out);
                }
                let err_a = if sa.success() {
                    String::new()
                } else {
                    drain_stderr(&mut a)
                };
                let err_b = if sb.success() {
                    String::new()
                } else {
                    drain_stderr(&mut b)
                };
                if is_bind_failure(&err_a) || is_bind_failure(&err_b) {
                    return None;
                }
                panic!(
                    "instance exited nonzero: a={sa:?} b={sb:?}\n-- a --\n{err_a}\n-- b --\n{err_b}"
                );
            }
            (Some(sa), None) if !sa.success() => {
                let err_a = drain_stderr(&mut a);
                kill(&mut b);
                if is_bind_failure(&err_a) {
                    return None;
                }
                panic!("instance a exited nonzero: {sa:?}\n{err_a}");
            }
            (None, Some(sb)) if !sb.success() => {
                let err_b = drain_stderr(&mut b);
                kill(&mut a);
                if is_bind_failure(&err_b) {
                    return None;
                }
                panic!("instance b exited nonzero: {sb:?}\n{err_b}");
            }
            _ => {
                if Instant::now() >= deadline {
                    kill(&mut a);
                    kill(&mut b);
                    panic!(
                        "exchange did not finish within the deadline\n-- a --\n{}\n-- b --\n{}",
                        drain_stderr(&mut a),
                        drain_stderr(&mut b),
                    );
                }
                sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Spawns one instance and scripts the peer side from `socket`. Returns the
/// instance's flushed event log on a clean exit, `None` on a bind failure.
fn run_scripted_attempt(
    deadline: Instant,
    dir: &TempDir,
    attempt: u32,
    socket: &UdpSocket,
    s_addr: SocketAddr,
    fixture: &Path,
) -> Option<(Vec<u8>, Vec<Vec<u8>>)> {
    let port = free_port();
    let events = dir.file(&format!("scripted_events_{attempt}.jsonl"));
    let mut child = spawn_instance(port, s_addr, fixture, None, &events);
    let mut datagrams = Vec::new();

    // The instance pings from startup, so a first datagram proves it is bound
    // and will receive ours.
    if !wait_for_startup_collecting(socket, &mut child, deadline, &mut datagrams) {
        match child.try_wait().expect("try_wait scripted") {
            Some(status) => {
                let err = drain_stderr(&mut child);
                if is_bind_failure(&err) {
                    return None;
                }
                panic!("instance exited before it came up: {status:?}\n{err}");
            }
            None => {
                kill(&mut child);
                panic!(
                    "instance never sent a startup ping\n{}",
                    drain_stderr(&mut child)
                );
            }
        }
    }

    let target = peer(port);
    // Sequences start at 1: adoption must not require sequence 0 (a "lost" first ping).
    let mut seq = 1;
    send_ping(socket, target, seq, false); // connect, peer starts unmuted (no event)
    seq += 1;
    drain_for_collecting(socket, Duration::from_millis(300), &mut datagrams);
    send_ping(socket, target, seq, true); // -> peer_muted true
    seq += 1;
    drain_for_collecting(socket, Duration::from_millis(300), &mut datagrams);
    send_ping(socket, target, seq, false); // -> peer_muted false, then we go silent

    loop {
        if let Some(status) = child.try_wait().expect("try_wait scripted") {
            if status.success() {
                let events = std::fs::read(&events).expect("read scripted events");
                return Some((events, datagrams));
            }
            let err = drain_stderr(&mut child);
            if is_bind_failure(&err) {
                return None;
            }
            panic!("instance exited nonzero: {status:?}\n{err}");
        }
        if Instant::now() >= deadline {
            kill(&mut child);
            panic!(
                "instance did not exit after going silent\n{}",
                drain_stderr(&mut child)
            );
        }
        drain_for_collecting(socket, Duration::from_millis(20), &mut datagrams);
    }
}

/// Spawns one instance, keeps the scripted peer alive ~1 s, then goes silent so the
/// instance's liveness timeout marks it gone and it exits on its own. Returns the
/// flushed event log on a clean exit, `None` on a bind failure.
fn run_stalled_attempt(
    deadline: Instant,
    dir: &TempDir,
    attempt: u32,
    socket: &UdpSocket,
    s_addr: SocketAddr,
    fixture: &Path,
) -> Option<Vec<u8>> {
    let port = free_port();
    let events = dir.file(&format!("stalled_events_{attempt}.jsonl"));
    let mut child = spawn_instance(port, s_addr, fixture, None, &events);

    if !wait_for_startup(socket, &mut child, deadline) {
        match child.try_wait().expect("try_wait stalled") {
            Some(status) => {
                let err = drain_stderr(&mut child);
                if is_bind_failure(&err) {
                    return None;
                }
                panic!("instance exited before it came up: {status:?}\n{err}");
            }
            None => {
                kill(&mut child);
                panic!(
                    "instance never sent a startup ping\n{}",
                    drain_stderr(&mut child)
                );
            }
        }
    }

    let target = peer(port);
    // Keep the peer alive for ~1 s with advancing sequences, then go silent: the
    // instance's liveness timeout (>3 s) must then mark it gone and drive a clean exit.
    let mut seq = 1;
    send_ping(socket, target, seq, false);
    for _ in 0..2 {
        seq += 1;
        drain_for(socket, Duration::from_millis(400));
        send_ping(socket, target, seq, false);
    }

    loop {
        if let Some(status) = child.try_wait().expect("try_wait stalled") {
            if status.success() {
                return Some(std::fs::read(&events).expect("read stalled events"));
            }
            let err = drain_stderr(&mut child);
            if is_bind_failure(&err) {
                return None;
            }
            panic!("instance exited nonzero: {status:?}\n{err}");
        }
        if Instant::now() >= deadline {
            kill(&mut child);
            panic!(
                "instance did not exit after the peer went silent\n{}",
                drain_stderr(&mut child)
            );
        }
        drain_for(socket, Duration::from_millis(20));
    }
}

/// Spawns one instance, feeds it only v2 traffic (which never connects), then the
/// real v3 pings, then goes silent so the liveness timeout drives the clean exit.
/// Returns the flushed event log on a clean exit, `None` on a bind failure.
fn run_mixed_version_attempt(
    deadline: Instant,
    dir: &TempDir,
    attempt: u32,
    socket: &UdpSocket,
    s_addr: SocketAddr,
    fixture: &Path,
) -> Option<Vec<u8>> {
    let port = free_port();
    let events = dir.file(&format!("mixed_events_{attempt}.jsonl"));
    let mut child = spawn_instance(port, s_addr, fixture, None, &events);

    if !wait_for_startup(socket, &mut child, deadline) {
        match child.try_wait().expect("try_wait mixed") {
            Some(status) => {
                let err = drain_stderr(&mut child);
                if is_bind_failure(&err) {
                    return None;
                }
                panic!("instance exited before it came up: {status:?}\n{err}");
            }
            None => {
                kill(&mut child);
                panic!(
                    "instance never sent a startup ping\n{}",
                    drain_stderr(&mut child)
                );
            }
        }
    }

    let target = peer(port);
    // Phase 1: only v2 traffic, spread over >2 s so a stats line lands mid-phase.
    // The instance stays Waiting while malformed climbs to V2_DATAGRAMS.
    for seq in 0..(V2_DATAGRAMS - 1) {
        send_v2_ping(socket, target, seq, false);
        drain_for(socket, Duration::from_millis(400));
    }
    send_v2_audio(socket, target);
    drain_for(socket, Duration::from_millis(1200));

    // Phase 2: valid v3 pings connect, then silence lets the liveness timeout exit.
    let mut seq = 1;
    send_ping(socket, target, seq, false);
    for _ in 0..2 {
        seq += 1;
        drain_for(socket, Duration::from_millis(400));
        send_ping(socket, target, seq, false);
    }

    loop {
        if let Some(status) = child.try_wait().expect("try_wait mixed") {
            if status.success() {
                return Some(std::fs::read(&events).expect("read mixed events"));
            }
            let err = drain_stderr(&mut child);
            if is_bind_failure(&err) {
                return None;
            }
            panic!("instance exited nonzero: {status:?}\n{err}");
        }
        if Instant::now() >= deadline {
            kill(&mut child);
            panic!(
                "instance did not exit after the peer went silent\n{}",
                drain_stderr(&mut child)
            );
        }
        drain_for(socket, Duration::from_millis(20));
    }
}

struct CollisionOutcome {
    code: Option<i32>,
    stderr: String,
}

/// Spawns one instance with an explicit `--seat`, then poses as a peer claiming the same seat
/// with a winning (lower-epoch) ordering key. Returns the loser's exit outcome, `None` on a bind
/// failure. Mirrors the scripted attempt's retry shape.
fn run_collision_attempt(
    deadline: Instant,
    dir: &TempDir,
    attempt: u32,
    socket: &UdpSocket,
    s_addr: SocketAddr,
    fixture: &Path,
) -> Option<CollisionOutcome> {
    let port = free_port();
    let events = dir.file(&format!("collision_events_{attempt}.jsonl"));
    let mut child = spawn_instance_seat(port, s_addr, fixture, None, &events, Some(COLLISION_SEAT));

    if !wait_for_startup(socket, &mut child, deadline) {
        match child.try_wait().expect("try_wait collision") {
            Some(status) => {
                let err = drain_stderr(&mut child);
                if is_bind_failure(&err) {
                    return None;
                }
                panic!("instance exited before it came up: {status:?}\n{err}");
            }
            None => {
                kill(&mut child);
                panic!(
                    "instance never sent a startup ping\n{}",
                    drain_stderr(&mut child)
                );
            }
        }
    }

    let target = peer(port);
    // Epoch 1000 sits far below the instance's real ms-since-Unix-epoch, so its ordering key is
    // the higher one: it is the loser and must exit. Resend so a lost first claim still lands.
    let mut seq = 1;
    send_claim_ping(socket, target, 1_000, seq, COLLISION_SEAT);

    loop {
        if let Some(status) = child.try_wait().expect("try_wait collision") {
            let stderr = drain_stderr(&mut child);
            if is_bind_failure(&stderr) {
                return None;
            }
            return Some(CollisionOutcome {
                code: status.code(),
                stderr,
            });
        }
        if Instant::now() >= deadline {
            kill(&mut child);
            panic!(
                "instance did not exit after the winning seat claim\n{}",
                drain_stderr(&mut child)
            );
        }
        seq += 1;
        send_claim_ping(socket, target, 1_000, seq, COLLISION_SEAT);
        drain_for(socket, Duration::from_millis(50));
    }
}

// Realtime process-spawning tests are serialised: under the parallel test harness up to six
// pairs of realtime binaries otherwise contend for the CPU, starving the paced sources and
// flaking the tone analysis. Poisoning is ignored - a prior test's panic must not cascade.
static REALTIME: Mutex<()> = Mutex::new(());

fn realtime_lock() -> MutexGuard<'static, ()> {
    REALTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn with_retries<T>(mut attempt: impl FnMut(u32) -> Option<T>) -> T {
    for i in 0..3 {
        if let Some(value) = attempt(i) {
            return value;
        }
    }
    panic!("all three attempts hit a socket bind failure");
}

fn wait_for_startup(socket: &UdpSocket, child: &mut Child, deadline: Instant) -> bool {
    wait_for_startup_collecting(socket, child, deadline, &mut Vec::new())
}

fn wait_for_startup_collecting(
    socket: &UdpSocket,
    child: &mut Child,
    deadline: Instant,
    datagrams: &mut Vec<Vec<u8>>,
) -> bool {
    let mut buf = [0u8; 65_536];
    loop {
        if child.try_wait().expect("try_wait startup").is_some() || Instant::now() >= deadline {
            return false;
        }
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        if let Ok((len, _)) = socket.recv_from(&mut buf) {
            datagrams.push(buf[..len].to_vec());
            return true;
        }
    }
}

fn drain_for(socket: &UdpSocket, dur: Duration) {
    drain_for_collecting(socket, dur, &mut Vec::new());
}

fn drain_for_collecting(socket: &UdpSocket, dur: Duration, datagrams: &mut Vec<Vec<u8>>) {
    let end = Instant::now() + dur;
    let mut buf = [0u8; 65_536];
    loop {
        let now = Instant::now();
        if now >= end {
            return;
        }
        let slice = (end - now).min(Duration::from_millis(20));
        socket.set_read_timeout(Some(slice)).unwrap();
        if let Ok(len) = socket.recv(&mut buf) {
            datagrams.push(buf[..len].to_vec());
        }
    }
}

// --- Process helpers -------------------------------------------------------

// Kills and reaps the child on drop, so no panic path leaves a live binary
// holding a UDP port. After a try_wait reap, kill fails harmlessly and wait
// returns the cached status.
struct Reaper(Child);

impl Drop for Reaper {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
            eprintln!("reaped a live child\n{}", drain_stderr(&mut self.0));
        } else {
            let _ = self.0.wait();
        }
    }
}

impl std::ops::Deref for Reaper {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Reaper {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

fn spawn_instance(
    port: u16,
    peer: SocketAddr,
    source: &Path,
    sink: Option<&Path>,
    events: &Path,
) -> Reaper {
    spawn_instance_seat(port, peer, source, sink, events, None)
}

fn spawn_instance_seat(
    port: u16,
    peer: SocketAddr,
    source: &Path,
    sink: Option<&Path>,
    events: &Path,
    seat: Option<u8>,
) -> Reaper {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_resonance"));
    cmd.arg("--port")
        .arg(port.to_string())
        .arg("--peer")
        .arg(peer.to_string())
        .arg("--headless")
        .arg("--source")
        .arg(source);
    if let Some(sink) = sink {
        cmd.arg("--sink").arg(sink);
    }
    if let Some(seat) = seat {
        cmd.arg("--seat").arg(seat.to_string());
    }
    cmd.arg("--events").arg(events);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    Reaper(cmd.spawn().expect("spawn resonance binary"))
}

fn drain_stderr(child: &mut Child) -> String {
    let mut text = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut text);
    }
    text
}

fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn is_bind_failure(stderr: &str) -> bool {
    stderr.contains("Could not bind the network socket")
}

fn peer(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn free_ports() -> (u16, u16) {
    (free_port(), free_port())
}

fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("read ephemeral port")
        .port()
}

// --- Protocol bytes (spec §Protocol, hand-crafted) -------------------------

fn send_ping(socket: &UdpSocket, target: SocketAddr, sequence: u64, muted: bool) {
    socket
        .send_to(&encode_ping(7, sequence, muted), target)
        .expect("send ping");
}

fn send_claim_ping(socket: &UdpSocket, target: SocketAddr, epoch: u64, sequence: u64, seat: u8) {
    let mut bytes = Vec::with_capacity(24);
    bytes.push(3); // version
    bytes.push(2); // type: ping
    bytes.extend_from_slice(&epoch.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 4]); // bytes 18-21 reserved
    bytes.push(0); // byte 22 mute flag: unmuted
    bytes.push(seat); // byte 23 seat claim
    debug_assert_eq!(bytes.len(), 24);
    socket.send_to(&bytes, target).expect("send claim ping");
}

fn encode_ping(epoch: u64, sequence: u64, muted: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(24);
    bytes.push(3); // version
    bytes.push(2); // type: ping
    bytes.extend_from_slice(&epoch.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 4]); // bytes 18-21 reserved
    bytes.push(u8::from(muted)); // byte 22 mute flag
    bytes.push(255); // byte 23 seat: unclaimed
    debug_assert_eq!(bytes.len(), 24);
    bytes
}

// v2 datagrams use the complete old wire layout; a v3 binary rejects them on the
// version byte alone, so each one increments malformed and never connects.
fn send_v2_ping(socket: &UdpSocket, target: SocketAddr, sequence: u64, muted: bool) {
    let mut bytes = Vec::with_capacity(24);
    bytes.push(2); // v2 version
    bytes.push(2); // type: ping
    bytes.extend_from_slice(&7u64.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 4]); // bytes 18-21 reserved
    bytes.push(u8::from(muted)); // byte 22 mute flag
    bytes.push(255); // byte 23 seat: unclaimed
    debug_assert_eq!(bytes.len(), 24);
    socket.send_to(&bytes, target).expect("send v2 ping");
}

fn send_v2_audio(socket: &UdpSocket, target: SocketAddr) {
    let mut bytes = Vec::new();
    bytes.push(2); // v2 version
    bytes.push(1); // type: audio
    bytes.extend_from_slice(&7u64.to_le_bytes()); // epoch
    bytes.extend_from_slice(&0u64.to_le_bytes()); // sequence
    bytes.extend_from_slice(&RATE.to_le_bytes()); // rate
    bytes.extend_from_slice(&0.25f32.to_le_bytes()); // one sample
    socket.send_to(&bytes, target).expect("send v2 audio");
}

// --- Fixtures and WAV IO ---------------------------------------------------

fn write_tone_wav(path: &Path, freq: f64, duration_s: f64) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("create fixture wav");
    let frames = (duration_s * f64::from(RATE)) as u32;
    for n in 0..frames {
        let sample =
            0.5 * (2.0 * std::f64::consts::PI * freq * f64::from(n) / f64::from(RATE)).sin();
        writer
            .write_sample(sample as f32)
            .expect("write fixture sample");
    }
    writer.finalize().expect("finalize fixture wav");
}

fn read_wav(path: &Path) -> (hound::WavSpec, Vec<f32>) {
    let mut reader =
        hound::WavReader::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let spec = reader.spec();
    let samples = reader
        .samples::<f32>()
        .map(|s| s.expect("read f32 sample"))
        .collect();
    (spec, samples)
}

// --- Tone oracle -----------------------------------------------------------

fn analyse_sink(
    sink: &Path,
    own_connected_t: u64,
    peer_freq: f64,
    own_freq: f64,
    peer_fixture: &Path,
    near_response_sq: f64,
    tag: &str,
) {
    let samples = read_stereo_sink(sink, tag);
    let left: Vec<f32> = samples.iter().step_by(2).copied().collect();

    let floor =
        FLOOR_COEFF * near_response_sq * fixture_window_energy(peer_fixture, peer_freq, tag);
    assert!(floor > 0.0, "{tag} response-derived floor must be positive");

    let anchor = own_connected_t as usize * 48 + GUARD;
    assert!(
        left.len() >= anchor + WINDOWS * WINDOW,
        "{tag} too short for the analysis span: {} < {}",
        left.len(),
        anchor + WINDOWS * WINDOW,
    );

    let energies: Vec<(f64, f64)> = (0..WINDOWS)
        .map(|w| {
            let start = anchor + w * WINDOW;
            let win = &left[start..start + WINDOW];
            (
                goertzel_energy(win, peer_freq),
                goertzel_energy(win, own_freq),
            )
        })
        .collect();
    let passed = energies
        .iter()
        .filter(|&&(peer_e, own_e)| peer_e >= floor && peer_e >= 10.0 * own_e && own_e < floor)
        .count();

    let (peer0, own0) = energies[0];
    eprintln!(
        "{tag}: floor={floor:.4} passed={passed}/{WINDOWS} window0 peer_e={peer0:.4} own_e={own0:.6}"
    );
    assert!(
        passed >= 18,
        "{tag}: only {passed}/{WINDOWS} windows showed the peer tone above floor and >=10x own",
    );
}

/// Asserts the peer tone dominates the near ear over the far ear in the sink. `k` is the
/// measured near/far energy ratio with margin; the floor is the same anti-silence anchor as
/// the default run. Reciprocity is asserted by the two sinks carrying opposite `near_ear`.
#[allow(clippy::too_many_arguments)]
fn analyse_seat_sink(
    sink: &Path,
    own_connected_t: u64,
    peer_freq: f64,
    near_ear: Ear,
    k: f64,
    near_response_sq: f64,
    peer_fixture: &Path,
    tag: &str,
) {
    let samples = read_stereo_sink(sink, tag);
    let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
    let right: Vec<f32> = samples.iter().skip(1).step_by(2).copied().collect();
    let (near, far) = match near_ear {
        Ear::Left => (&left, &right),
        Ear::Right => (&right, &left),
    };

    let floor =
        FLOOR_COEFF * near_response_sq * fixture_window_energy(peer_fixture, peer_freq, tag);
    assert!(floor > 0.0, "{tag} response-derived floor must be positive");

    let anchor = own_connected_t as usize * 48 + GUARD;
    assert!(
        near.len() >= anchor + WINDOWS * WINDOW,
        "{tag} too short for the analysis span: {} < {}",
        near.len(),
        anchor + WINDOWS * WINDOW,
    );

    let energies: Vec<(f64, f64)> = (0..WINDOWS)
        .map(|w| {
            let start = anchor + w * WINDOW;
            (
                goertzel_energy(&near[start..start + WINDOW], peer_freq),
                goertzel_energy(&far[start..start + WINDOW], peer_freq),
            )
        })
        .collect();
    let passed = energies
        .iter()
        .filter(|&&(near_e, far_e)| near_e >= k * far_e && near_e >= floor)
        .count();

    let (near0, far0) = energies[0];
    eprintln!(
        "{tag}: floor={floor:.1} k={k} passed={passed}/{WINDOWS} window0 near_e={near0:.1} far_e={far0:.1}"
    );
    assert!(
        passed >= 18,
        "{tag}: only {passed}/{WINDOWS} windows showed the near ear >= {k}x the far ear above floor",
    );
}

fn read_stereo_sink(sink: &Path, tag: &str) -> Vec<f32> {
    let (spec, samples) = read_wav(sink);
    assert_eq!(spec.channels, 2, "{tag} is stereo");
    assert_eq!(spec.sample_rate, 48_000, "{tag} is 48 kHz");
    assert_eq!(
        spec.sample_format,
        hound::SampleFormat::Float,
        "{tag} is 32-bit float"
    );
    samples
}

fn fixture_window_energy(peer_fixture: &Path, freq: f64, tag: &str) -> f64 {
    let (_, fixture) = read_wav(peer_fixture);
    assert!(
        fixture.len() >= GUARD + WINDOW,
        "{tag} peer fixture long enough for a floor window"
    );
    goertzel_energy(&fixture[GUARD..GUARD + WINDOW], freq)
}

/// Plain Goertzel band energy at `freq`, N = `samples.len()`, rate 48 kHz.
fn goertzel_energy(samples: &[f32], freq: f64) -> f64 {
    let n = samples.len() as f64;
    let k = (freq * n / f64::from(RATE)).round();
    let coeff = 2.0 * (2.0 * std::f64::consts::PI * k / n).cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &x in samples {
        let s = f64::from(x) + coeff * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    s2 * s2 + s1 * s1 - coeff * s1 * s2
}

// --- Strict JSONL parse + schema asserts -----------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Str(String),
    Int(u64),
    Bool(bool),
}

struct LogLine {
    event: String,
    t: u64,
    muted: Option<bool>,
    counters: Option<[u64; 5]>,
}

fn parse_log(text: &str) -> Vec<LogLine> {
    text.lines().map(parse_log_line).collect()
}

fn parse_log_line(line: &str) -> LogLine {
    let pairs = parse_flat_object(line);
    assert_eq!(pairs[0].0, "event", "first key must be `event`: {line}");
    let event = match &pairs[0].1 {
        Value::Str(s) => s.clone(),
        other => panic!("event value must be a string, got {other:?}: {line}"),
    };
    let int = |key: &str| -> Option<u64> {
        pairs.iter().find(|(k, _)| k == key).map(|(_, v)| match v {
            Value::Int(n) => *n,
            other => panic!("{key} must be an integer, got {other:?}: {line}"),
        })
    };
    let t = int("t").unwrap_or_else(|| panic!("line missing integer t: {line}"));

    let mut muted = None;
    let mut counters = None;
    match event.as_str() {
        "peer_connected" | "peer_lost" => {
            assert_eq!(pairs.len(), 2, "{event} carries only event and t: {line}");
        }
        "peer_muted" => {
            assert_eq!(pairs.len(), 3, "peer_muted carries event, t, muted: {line}");
            let flag = pairs
                .iter()
                .find(|(k, _)| k == "muted")
                .unwrap_or_else(|| panic!("peer_muted missing muted: {line}"));
            muted = Some(match &flag.1 {
                Value::Bool(b) => *b,
                other => panic!("muted must be a bool, got {other:?}: {line}"),
            });
        }
        "stats" => {
            assert_eq!(
                pairs.len(),
                7,
                "stats carries event, t and five counters: {line}"
            );
            let c = |key: &str| int(key).unwrap_or_else(|| panic!("stats missing {key}: {line}"));
            counters = Some([
                c("underruns"),
                c("outbound_overflows"),
                c("playout_overflows"),
                c("malformed"),
                c("stale"),
            ]);
        }
        other => panic!("unknown event type {other:?}: {line}"),
    }
    LogLine {
        event,
        t,
        muted,
        counters,
    }
}

/// Parses one flat JSON object of the writer's schema: string keys, values that
/// are quoted strings (no escapes, no separators inside), unsigned integers, or
/// booleans. Anything else panics - that is the rejection.
fn parse_flat_object(text: &str) -> Vec<(String, Value)> {
    let mut rest = text.strip_prefix('{').expect("expected opening brace");
    let mut pairs = Vec::new();
    loop {
        rest = rest.strip_prefix('"').expect("expected key quote");
        let end = rest.find('"').expect("unterminated key");
        assert!(!rest[..end].contains('\\'), "schema keys have no escapes");
        let key = rest[..end].to_string();
        rest = rest[end + 1..]
            .strip_prefix(':')
            .expect("expected colon after key");
        let value_len = rest.find([',', '}']).expect("unterminated value");
        let value = parse_value(&rest[..value_len]);
        pairs.push((key, value));
        let (sep, after) = rest[value_len..].split_at(1);
        rest = after;
        match sep {
            "," => {}
            "}" => break,
            _ => unreachable!(),
        }
    }
    assert!(rest.is_empty(), "trailing bytes after object: {rest:?}");
    pairs
}

fn parse_value(raw: &str) -> Value {
    match raw {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 => {
            let inner = &raw[1..raw.len() - 1];
            assert!(!inner.contains('\\'), "schema strings have no escapes");
            Value::Str(inner.to_string())
        }
        _ => {
            assert!(
                !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()),
                "invalid value {raw:?}"
            );
            Value::Int(raw.parse().expect("integer value"))
        }
    }
}

fn assert_log_common(log: &[LogLine]) {
    assert!(!log.is_empty(), "event log is empty");
    for pair in log.windows(2) {
        assert!(
            pair[1].t >= pair[0].t,
            "t must be non-decreasing: {} then {}",
            pair[0].t,
            pair[1].t
        );
    }
    let stats: Vec<[u64; 5]> = log.iter().filter_map(|l| l.counters).collect();
    for pair in stats.windows(2) {
        for (prev, curr) in pair[0].iter().zip(pair[1].iter()) {
            assert!(
                curr >= prev,
                "a stats counter decreased: {prev} then {curr}"
            );
        }
    }
    assert_eq!(
        log.iter().filter(|l| l.event == "peer_connected").count(),
        1,
        "exactly one peer_connected"
    );
    assert_eq!(
        log.iter().filter(|l| l.event == "peer_lost").count(),
        1,
        "exactly one peer_lost"
    );
}

fn assert_stats_cadence(log: &[LogLine]) {
    let count = log.iter().filter(|l| l.counters.is_some()).count() as u64;
    let last_t = log.last().unwrap().t;
    let expected = (last_t / 1000).saturating_sub(1);
    assert!(
        count >= expected,
        "expected >= {expected} stats lines for a {last_t}ms log, got {count}"
    );
}

fn connected_t(log: &[LogLine]) -> u64 {
    log.iter()
        .find(|l| l.event == "peer_connected")
        .expect("peer_connected present")
        .t
}

// --- Temp dir --------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("resonance_e2e_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn read_to_string(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}
