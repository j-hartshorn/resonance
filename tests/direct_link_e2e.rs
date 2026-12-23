use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use std::f32::consts::TAU;
use std::io::{Read, Write};
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread::sleep;
use std::time::{Duration, Instant};

const RATE: u32 = 48_000;
const TONE_FRAMES: usize = RATE as usize * 2;
const SOURCE_A_FRAMES: usize = TONE_FRAMES + 137;
const SOURCE_B_FRAMES: usize = TONE_FRAMES + RATE as usize / 100 + 137;
const SOURCE_FRAMES: usize = SOURCE_B_FRAMES;
const WINDOW: usize = RATE as usize / 10;
const WINDOWS: usize = 10;
const GUARD: usize = RATE as usize / 2;
const LEFT_RESPONSE_SQ_1000: f64 = 1.2887;
const LEFT_RESPONSE_SQ_440: f64 = 0.3072;
const DEADLINE: Duration = Duration::from_secs(15);
const FAILURE_SOURCE_FRAMES: usize = RATE as usize * 2;
const CAPABILITY_PREFIX: &str = "resonance://join/";
const BOOTSTRAP_DOMAIN: &[u8] = b"resonance/bootstrap/v1\0";

static SERIAL: Mutex<()> = Mutex::new(());

#[test]
fn process_failures_are_bounded_redacted_and_preserve_admission_and_ownership() {
    let _serial = serial_lock();
    let dir = TempDir::new();
    let source = dir.file("silence.wav");
    write_silent_source(&source);

    let minter_sink = dir.file("minter-out.wav");
    let minter_events = dir.file("minter-events.jsonl");
    let link = dir.file("link");
    let stale_link = dir.file("stale-link");
    let wrong_link = dir.file("wrong-link");
    let unrelated = dir.file("unrelated");
    let started = Instant::now();
    let mut minter = spawn(&source, &minter_sink, &minter_events, "--mint-link", &link);
    wait_for_mint(&mut minter, &minter_events, &link, started + DEADLINE);

    let uri = std::fs::read_to_string(&link).unwrap();
    let capability = TestCapability::parse(&uri);
    std::fs::write(&stale_link, &uri).unwrap();
    let wrong_uri = capability.tampered_uri();
    let wrong_capability = TestCapability::parse(&wrong_uri);
    std::fs::write(&wrong_link, &wrong_uri).unwrap();
    std::fs::write(&unrelated, b"not owned by the minter").unwrap();
    let secrets = secret_fragments([&capability, &wrong_capability]);

    let wrong_sink = dir.file("wrong-out.wav");
    let wrong_events = dir.file("wrong-events.jsonl");
    let mut wrong = spawn(
        &source,
        &wrong_sink,
        &wrong_events,
        "--join-link",
        &wrong_link,
    );
    assert_pre_ready_failure(
        "wrong-secret join",
        &mut wrong,
        &wrong_events,
        &wrong_sink,
        None,
        &secrets,
        Instant::now() + Duration::from_secs(5),
    );
    assert_failed_bootstrap_events(
        &read_events(&wrong_events),
        &wrong_capability,
        "wrong-secret join",
        "failed_io",
        "failed",
    );
    assert_eq!(std::fs::read_to_string(&link).unwrap(), uri);
    assert!(minter.try_wait().unwrap().is_none());

    let holder = ReservationHolder::connect(&capability);
    let busy_sink = dir.file("busy-out.wav");
    let busy_events = dir.file("busy-events.jsonl");
    let mut busy = spawn(&source, &busy_sink, &busy_events, "--join-link", &link);
    assert_pre_ready_failure(
        "provisionally busy join",
        &mut busy,
        &busy_events,
        &busy_sink,
        Some("direct-link seat is provisionally reserved"),
        &secrets,
        Instant::now() + Duration::from_secs(5),
    );
    assert_failed_bootstrap_events(
        &read_events(&busy_events),
        &capability,
        "provisionally busy join",
        "busy",
        "busy",
    );
    drop(holder);
    sleep(Duration::from_millis(100));

    let joiner_sink = dir.file("joiner-out.wav");
    let joiner_events = dir.file("joiner-events.jsonl");
    let mut joiner = spawn(&source, &joiner_sink, &joiner_events, "--join-link", &link);
    let ready = wait_for_ready(
        &mut minter,
        &mut joiner,
        &minter_events,
        &joiner_events,
        started + DEADLINE,
    );

    let full_sink = dir.file("full-out.wav");
    let full_events = dir.file("full-events.jsonl");
    let mut full = spawn(&source, &full_sink, &full_events, "--join-link", &link);
    assert_pre_ready_failure(
        "full direct link",
        &mut full,
        &full_events,
        &full_sink,
        Some("direct-link room is full"),
        &secrets,
        Instant::now() + Duration::from_secs(5),
    );
    assert_failed_bootstrap_events(
        &read_events(&full_events),
        &capability,
        "full direct link",
        "full",
        "full",
    );

    let (minter_status, joiner_status) = wait_pair(
        &mut minter,
        &mut joiner,
        ready + Duration::from_secs(3),
        started + DEADLINE,
    );
    let minter_stdout = drain(&mut minter.stdout);
    let minter_stderr = drain(&mut minter.stderr);
    let joiner_stdout = drain(&mut joiner.stdout);
    let joiner_stderr = drain(&mut joiner.stderr);
    assert!(
        minter_status.success() && joiner_status.success(),
        "replacement pair failed: minter={minter_status:?} joiner={joiner_status:?}\nminter stderr: {minter_stderr}\njoiner stderr: {joiner_stderr}"
    );
    for (label, output) in [
        ("minter stdout", minter_stdout.as_str()),
        ("minter stderr", minter_stderr.as_str()),
        ("joiner stdout", joiner_stdout.as_str()),
        ("joiner stderr", joiner_stderr.as_str()),
    ] {
        assert!(output.is_empty(), "{label}: {output}");
        assert_redacted(label, output, &secrets);
    }
    let minter_log = std::fs::read_to_string(&minter_events).unwrap();
    let joiner_log = std::fs::read_to_string(&joiner_events).unwrap();
    assert_session_log_redacted("minter events", &minter_log, &secrets);
    assert_session_log_redacted("joiner events", &joiner_log, &secrets);
    assert_ready_events(&parse_events(&minter_log), 0);
    assert_ready_events(&parse_events(&joiner_log), 1);
    assert_minter_setup_events(&parse_events(&minter_log), &capability);
    assert_joined_events(&parse_events(&joiner_log), &capability);
    assert_ice_progress(&parse_events(&minter_log), "minter");
    assert_ice_progress(&parse_events(&joiner_log), "joiner");

    assert!(!link.exists(), "the minter left its owned link behind");
    assert_eq!(std::fs::read_to_string(&stale_link).unwrap(), uri);
    assert_eq!(std::fs::read_to_string(&wrong_link).unwrap(), wrong_uri);
    assert_eq!(
        std::fs::read(&unrelated).unwrap(),
        b"not owned by the minter"
    );

    let stale_sink = dir.file("stale-out.wav");
    let stale_events = dir.file("stale-events.jsonl");
    let mut stale = spawn(
        &source,
        &stale_sink,
        &stale_events,
        "--join-link",
        &stale_link,
    );
    assert_pre_ready_failure(
        "stale join",
        &mut stale,
        &stale_events,
        &stale_sink,
        None,
        &secrets,
        Instant::now() + Duration::from_secs(5),
    );
    assert_failed_bootstrap_events(
        &read_events(&stale_events),
        &capability,
        "stale join",
        "refused",
        "unreachable",
    );
}

#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "real-time audio assertions run in the release E2E gate"
)]
fn loopback_link_exchanges_spatial_tones_tail_and_cleans_up() {
    let _serial = serial_lock();
    let dir = TempDir::new();
    let source_a = dir.file("a.wav");
    let source_b = dir.file("b.wav");
    let sink_a = dir.file("a-out.wav");
    let sink_b = dir.file("b-out.wav");
    let events_a = dir.file("a-events.jsonl");
    let events_b = dir.file("b-events.jsonl");
    let link = dir.file("link");
    write_sources(&source_a, &source_b);

    let started = Instant::now();
    let mut minter = spawn(&source_a, &sink_a, &events_a, "--mint-link", &link);
    wait_for_mint(&mut minter, &events_a, &link, started + DEADLINE);
    assert_eq!(
        std::fs::metadata(&link).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let capability = TestCapability::parse(&std::fs::read_to_string(&link).unwrap());
    let mut joiner = spawn(&source_b, &sink_b, &events_b, "--join-link", &link);
    let ready = wait_for_ready(
        &mut minter,
        &mut joiner,
        &events_a,
        &events_b,
        started + DEADLINE,
    );
    let terminal = ready
        + Duration::from_secs_f64(SOURCE_FRAMES as f64 / RATE as f64)
        + Duration::from_millis(250);

    let (minter_status, joiner_status) = wait_pair(
        &mut minter,
        &mut joiner,
        terminal + Duration::from_secs(1),
        started + DEADLINE,
    );
    let minter_stderr = drain(&mut minter.stderr);
    let joiner_stderr = drain(&mut joiner.stderr);
    assert!(
        minter_status.success() && joiner_status.success(),
        "direct pair failed: minter={minter_status:?} joiner={joiner_status:?}\nminter stderr: {minter_stderr}\njoiner stderr: {joiner_stderr}"
    );
    assert!(minter_stderr.is_empty(), "minter stderr: {minter_stderr}");
    assert!(joiner_stderr.is_empty(), "joiner stderr: {joiner_stderr}");
    assert!(drain(&mut minter.stdout).is_empty());
    assert!(drain(&mut joiner.stdout).is_empty());
    assert!(!link.exists(), "the minter left its owned link behind");

    let raw_a = std::fs::read_to_string(&events_a).unwrap();
    let raw_b = std::fs::read_to_string(&events_b).unwrap();
    let secrets = secret_fragments([&capability]);
    assert_session_log_redacted("minter events", &raw_a, &secrets);
    assert_session_log_redacted("joiner events", &raw_b, &secrets);
    let log_a = parse_events(&raw_a);
    let log_b = parse_events(&raw_b);
    assert_ice_progress(&log_a, "minter");
    assert_ice_progress(&log_b, "joiner");
    assert_minter_events(&log_a);
    assert_ready_events(&log_a, 0);
    assert_ready_events(&log_b, 1);
    assert_minter_setup_events(&log_a, &capability);
    assert_joined_events(&log_b, &capability);
    assert_zero_overflows(&log_a, "minter");
    assert_zero_overflows(&log_b, "joiner");

    let audio_a = read_sink(&sink_a);
    let audio_b = read_sink(&sink_b);
    assert_duration(&audio_a, connected_t(&log_a));
    assert_duration(&audio_b, connected_t(&log_b));
    assert_ahead_tone(
        &audio_a,
        connected_t(&log_a),
        1000.0,
        440.0,
        &source_b,
        LEFT_RESPONSE_SQ_1000,
        "minter sink",
    );
    assert_ahead_tone(
        &audio_b,
        connected_t(&log_b),
        440.0,
        1000.0,
        &source_a,
        LEFT_RESPONSE_SQ_440,
        "joiner sink",
    );
    assert_tail_reached(&audio_b, connected_t(&log_b));
}

fn serial_lock() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_silent_source(path: &Path) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for _ in 0..FAILURE_SOURCE_FRAMES {
        writer.write_sample(0.0_f32).unwrap();
    }
    writer.finalize().unwrap();
}

fn write_sources(a: &Path, b: &Path) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut a_writer = hound::WavWriter::create(a, spec).unwrap();
    let mut b_writer = hound::WavWriter::create(b, spec).unwrap();
    for frame in 0..SOURCE_A_FRAMES {
        let sample = if frame < TONE_FRAMES {
            0.45 * (TAU * 440.0 * frame as f32 / RATE as f32).sin()
        } else if (frame - TONE_FRAMES)
            .wrapping_mul(1_103_515_245)
            .wrapping_add(12_345)
            & (1 << 30)
            == 0
        {
            0.9
        } else {
            -0.9
        };
        a_writer.write_sample(sample).unwrap();
    }
    for frame in 0..SOURCE_B_FRAMES {
        let sample = 0.45 * (TAU * 1000.0 * frame as f32 / RATE as f32).sin();
        b_writer.write_sample(sample).unwrap();
    }
    a_writer.finalize().unwrap();
    b_writer.finalize().unwrap();
}

fn spawn(source: &Path, sink: &Path, events: &Path, link_flag: &str, link: &Path) -> Reaper {
    let mut command = Command::new(env!("CARGO_BIN_EXE_resonance"));
    command
        .arg("--headless")
        .arg("--source")
        .arg(source)
        .arg("--sink")
        .arg(sink)
        .arg("--events")
        .arg(events)
        .arg(link_flag)
        .arg(link)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Reaper(command.spawn().expect("spawn release resonance binary"))
}

fn assert_pre_ready_failure(
    label: &str,
    child: &mut Child,
    events: &Path,
    sink: &Path,
    diagnostic: Option<&str>,
    secrets: &[String],
    deadline: Instant,
) {
    let status = wait_for_exit(child, deadline, label);
    let stdout = drain(&mut child.stdout);
    let stderr = drain(&mut child.stderr);
    let event_log = std::fs::read_to_string(events).unwrap();

    assert_eq!(status.code(), Some(1), "{label} status: {status:?}");
    assert!(stdout.is_empty(), "{label} stdout: {stdout}");
    if let Some(diagnostic) = diagnostic {
        assert!(
            stderr.contains(diagnostic),
            "{label} missing diagnostic '{diagnostic}': {stderr}"
        );
    }
    for (channel, output) in [
        ("stdout", stdout.as_str()),
        ("stderr", stderr.as_str()),
        ("events", event_log.as_str()),
    ] {
        assert!(
            !output.contains("seat_assigned") && !output.contains("peer_connected"),
            "{label} announced readiness in {channel}: {output}"
        );
        assert_redacted(&format!("{label} {channel}"), output, secrets);
    }
    assert_session_log_redacted(&format!("{label} events"), &event_log, secrets);
    let events = parse_events(&event_log);
    assert_session_start_first(&events, label);
    assert!(
        events
            .iter()
            .all(|event| !LIFECYCLE_EVENTS.contains(&event.name.as_str())),
        "{label} emitted pre-readiness lifecycle events: {event_log}"
    );
    assert_silent_sink(sink, label);
}

fn wait_for_exit(child: &mut Child, deadline: Instant, label: &str) -> ExitStatus {
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "{label} did not exit in time");
        sleep(Duration::from_millis(10));
    }
}

fn assert_silent_sink(path: &Path, label: &str) {
    let mut reader = hound::WavReader::open(path).unwrap();
    assert!(
        reader.samples::<f32>().all(|sample| sample.unwrap() == 0.0),
        "{label} produced non-silent playout"
    );
}

fn assert_redacted(label: &str, output: &str, secrets: &[String]) {
    for secret in secrets {
        assert!(
            !output.contains(secret),
            "{label} leaked capability material: {output}"
        );
    }
}

fn assert_session_log_redacted(label: &str, log: &str, secrets: &[String]) {
    assert_redacted(label, log, secrets);
    for line in log.lines() {
        for forbidden in ["ice-ufrag", "ice-pwd", "fingerprint", "a="] {
            assert!(
                !line.contains(forbidden),
                "{label} leaked SDP material ({forbidden}): {line}"
            );
        }
    }
}

fn secret_fragments<'a>(capabilities: impl IntoIterator<Item = &'a TestCapability>) -> Vec<String> {
    capabilities
        .into_iter()
        .flat_map(|capability| {
            let mut fragments = vec![capability.uri.clone()];
            for material in [
                capability.secret.as_slice(),
                capability.context.as_slice(),
                capability.minter_to_joiner_key.as_slice(),
                capability.joiner_to_minter_key.as_slice(),
            ] {
                fragments.extend([
                    URL_SAFE_NO_PAD.encode(material),
                    material.iter().map(|byte| format!("{byte:02x}")).collect(),
                    material.iter().map(|byte| format!("{byte:02X}")).collect(),
                ]);
            }
            fragments
        })
        .collect()
}

struct TestCapability {
    uri: String,
    endpoints: Vec<SocketAddrV4>,
    secret: [u8; 32],
    context: [u8; 16],
    minter_to_joiner_key: [u8; 32],
    joiner_to_minter_key: [u8; 32],
}

impl TestCapability {
    fn parse(uri: &str) -> Self {
        let payload = URL_SAFE_NO_PAD
            .decode(uri.strip_prefix(CAPABILITY_PREFIX).unwrap())
            .unwrap();
        assert_eq!(payload[0], 2);
        let endpoint_count = usize::from(payload[1]);
        let media = &payload[2 + endpoint_count * 6..];
        let media_len = 2 + usize::from(media[0] + media[1]) * 6 + 32;
        assert_eq!(media.len(), media_len + 32);
        let endpoints = payload[2..2 + endpoint_count * 6]
            .as_chunks::<6>()
            .0
            .iter()
            .map(|bytes| {
                SocketAddrV4::new(
                    [bytes[0], bytes[1], bytes[2], bytes[3]].into(),
                    u16::from_be_bytes([bytes[4], bytes[5]]),
                )
            })
            .collect();
        let secret: [u8; 32] = media[media_len..].try_into().unwrap();
        Self {
            uri: uri.to_owned(),
            endpoints,
            secret,
            context: derive(&secret, b"context"),
            minter_to_joiner_key: derive(&secret, b"bootstrap/minter-to-joiner"),
            joiner_to_minter_key: derive(&secret, b"bootstrap/joiner-to-minter"),
        }
    }

    fn tampered_uri(&self) -> String {
        let mut payload = URL_SAFE_NO_PAD
            .decode(self.uri.strip_prefix(CAPABILITY_PREFIX).unwrap())
            .unwrap();
        *payload.last_mut().unwrap() ^= 1;
        format!("{CAPABILITY_PREFIX}{}", URL_SAFE_NO_PAD.encode(payload))
    }
}

fn derive<const N: usize>(secret: &[u8; 32], info: &[u8]) -> [u8; N] {
    let mut output = [0; N];
    Hkdf::<Sha256>::new(Some(b"resonance/direct-link/v2"), secret)
        .expand(info, &mut output)
        .unwrap();
    output
}

struct ReservationHolder {
    _stream: TcpStream,
}

impl ReservationHolder {
    fn connect(capability: &TestCapability) -> Self {
        let mut stream = capability
            .endpoints
            .iter()
            .find_map(|endpoint| {
                TcpStream::connect_timeout(&SocketAddr::V4(*endpoint), Duration::from_millis(500))
                    .ok()
            })
            .expect("connect independent bootstrap holder");
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();

        let nonce = [0x5a; 32];
        let hello = encode_hello(capability, nonce);
        stream.write_all(&hello).unwrap();
        let ready = read_bootstrap_frame(&mut stream);
        assert_authenticated_ready(capability, nonce, &ready);
        Self { _stream: stream }
    }
}

fn encode_hello(capability: &TestCapability, nonce: [u8; 32]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(125);
    encoded.extend_from_slice(&121_u32.to_be_bytes());
    encoded.extend_from_slice(b"RSB1");
    encoded.push(0x01);
    encoded.extend_from_slice(&capability.context);
    encoded.extend_from_slice(&nonce);
    encoded.extend_from_slice(&[0; 32]);
    encoded.extend_from_slice(&0_u32.to_be_bytes());
    let tag = sign(&capability.joiner_to_minter_key, &encoded[4..]);
    encoded.extend_from_slice(&tag);
    encoded
}

fn read_bootstrap_frame(stream: &mut TcpStream) -> Vec<u8> {
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix).unwrap();
    let frame_len = u32::from_be_bytes(prefix) as usize;
    assert!((121..=32_889).contains(&frame_len));
    let mut encoded = vec![0; 4 + frame_len];
    encoded[..4].copy_from_slice(&prefix);
    stream.read_exact(&mut encoded[4..]).unwrap();
    encoded
}

fn assert_authenticated_ready(capability: &TestCapability, nonce: [u8; 32], encoded: &[u8]) {
    assert_eq!(&encoded[4..8], b"RSB1");
    assert_eq!(encoded[8], 0x02);
    assert_eq!(&encoded[9..25], &capability.context);
    assert_eq!(&encoded[25..57], &nonce);
    assert_ne!(&encoded[57..89], &[0; 32]);
    assert_eq!(&encoded[89..93], &0_u32.to_be_bytes());
    let tag_start = encoded.len() - 32;
    let mut mac = Hmac::<Sha256>::new_from_slice(&capability.minter_to_joiner_key).unwrap();
    mac.update(BOOTSTRAP_DOMAIN);
    mac.update(&encoded[4..tag_start]);
    mac.verify_slice(&encoded[tag_start..]).unwrap();
}

fn sign(key: &[u8; 32], input: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(BOOTSTRAP_DOMAIN);
    mac.update(input);
    mac.finalize().into_bytes().into()
}

fn wait_for_mint(child: &mut Child, events: &Path, link: &Path, deadline: Instant) {
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let stderr = drain(&mut child.stderr);
            panic!("minter exited before publication: {status:?}\n{stderr}");
        }
        if link.exists()
            && std::fs::read_to_string(events).is_ok_and(|contents| {
                contents
                    .lines()
                    .any(|line| line.contains("\"link_minted\""))
            })
        {
            return;
        }
        assert!(Instant::now() < deadline, "minter did not publish in time");
        sleep(Duration::from_millis(10));
    }
}

fn wait_for_ready(
    minter: &mut Child,
    joiner: &mut Child,
    minter_events: &Path,
    joiner_events: &Path,
    deadline: Instant,
) -> Instant {
    loop {
        for (child, role) in [(&mut *minter, "minter"), (&mut *joiner, "joiner")] {
            if let Some(status) = child.try_wait().unwrap() {
                let stderr = drain(&mut child.stderr);
                panic!("{role} exited before both peers were ready: {status:?}\n{stderr}");
            }
        }
        let connected = |path: &Path| {
            std::fs::read_to_string(path).is_ok_and(|contents| {
                contents
                    .lines()
                    .any(|line| line.contains("\"peer_connected\""))
            })
        };
        if connected(minter_events) && connected(joiner_events) {
            return Instant::now();
        }
        assert!(
            Instant::now() < deadline,
            "direct pair did not become ready"
        );
        sleep(Duration::from_millis(10));
    }
}

fn wait_pair(
    minter: &mut Child,
    joiner: &mut Child,
    exit_deadline: Instant,
    safety_deadline: Instant,
) -> (ExitStatus, ExitStatus) {
    let mut minter_status = None;
    let mut joiner_status = None;
    loop {
        minter_status = minter_status.or_else(|| minter.try_wait().unwrap());
        joiner_status = joiner_status.or_else(|| joiner.try_wait().unwrap());
        if let (Some(minter_status), Some(joiner_status)) = (minter_status, joiner_status) {
            assert!(
                Instant::now() <= exit_deadline,
                "direct pair missed the readiness-anchored shutdown bound"
            );
            return (minter_status, joiner_status);
        }
        assert!(
            Instant::now() <= exit_deadline,
            "direct pair missed the readiness-anchored shutdown bound"
        );
        assert!(
            Instant::now() < safety_deadline,
            "direct pair missed its global safety deadline"
        );
        sleep(Duration::from_millis(10));
    }
}

struct Reaper(Child);

impl std::ops::Deref for Reaper {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Reaper {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn drain(stream: &mut Option<impl Read>) -> String {
    let mut text = String::new();
    if let Some(stream) = stream.as_mut() {
        stream.read_to_string(&mut text).unwrap();
    }
    text
}

#[derive(Debug)]
struct Event {
    raw: String,
    name: String,
    t: u64,
    seat: Option<u8>,
    overflows: Option<(u64, u64)>,
    receive_errors: Option<u64>,
    send_failures: Option<u64>,
}

fn parse_events(contents: &str) -> Vec<Event> {
    contents
        .lines()
        .map(|line| {
            let name = field(line, "event").trim_matches('"').to_owned();
            let t = field(line, "t").parse().unwrap();
            let seat = line
                .contains("\"seat\":")
                .then(|| field(line, "seat").parse().unwrap());
            let overflows = (name == "stats").then(|| {
                (
                    field(line, "outbound_overflows").parse().unwrap(),
                    field(line, "playout_overflows").parse().unwrap(),
                )
            });
            let receive_errors =
                (name == "stats").then(|| field(line, "receive_errors").parse().unwrap());
            let send_failures =
                (name == "stats").then(|| field(line, "send_failures").parse().unwrap());
            Event {
                raw: line.to_owned(),
                name,
                t,
                seat,
                overflows,
                receive_errors,
                send_failures,
            }
        })
        .collect()
}

fn field<'a>(line: &'a str, name: &str) -> &'a str {
    let key = format!("\"{name}\":");
    let rest = line.split_once(&key).unwrap().1;
    rest.split([',', '}']).next().unwrap()
}

const LIFECYCLE_EVENTS: [&str; 5] = [
    "link_minted",
    "seat_assigned",
    "peer_connected",
    "peer_lost",
    "peer_muted",
];

fn assert_session_start_first(events: &[Event], label: &str) {
    let first = events.first().map(|event| event.raw.as_str());
    assert!(
        first.is_some_and(|raw| raw.starts_with("{\"event\":\"session_start\",")
            && raw.ends_with(",\"mode\":\"headless\"}")),
        "{label} session log does not start with session_start: {first:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.name == "session_start")
            .count(),
        1,
        "{label} wrote more than one session_start"
    );
}

fn assert_minter_events(events: &[Event]) {
    assert_session_start_first(events, "minter");
    let minted = events
        .iter()
        .find(|event| LIFECYCLE_EVENTS.contains(&event.name.as_str()))
        .unwrap();
    assert_eq!(minted.name, "link_minted");
    assert_eq!(
        minted.raw,
        format!("{{\"event\":\"link_minted\",\"t\":{}}}", minted.t)
    );
}

fn assert_ready_events(events: &[Event], seat: u8) {
    assert_session_start_first(events, "ready peer");
    let connected = events
        .iter()
        .position(|event| event.name == "peer_connected")
        .unwrap();
    assert!(connected > 0);
    let assigned = &events[connected - 1];
    assert_eq!(assigned.name, "seat_assigned");
    assert_eq!(assigned.seat, Some(seat));
    assert_eq!(assigned.t, events[connected].t);
    assert_eq!(
        assigned.raw,
        format!(
            "{{\"event\":\"seat_assigned\",\"t\":{},\"seat\":{seat}}}",
            assigned.t
        )
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.name == "seat_assigned")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.name == "peer_connected")
            .count(),
        1
    );
    let ticked: Vec<&Event> = events
        .iter()
        .filter(|event| LIFECYCLE_EVENTS.contains(&event.name.as_str()) || event.name == "stats")
        .collect();
    for pair in ticked.windows(2) {
        assert!(pair[0].t <= pair[1].t, "event time moved backwards");
    }
}

fn assert_ice_progress(events: &[Event], label: &str) {
    let local = position(events, "local_candidates", label);
    let remote = position(events, "remote_candidates", label);
    let ice = position(events, "ice_state", label);
    let dtls = position(events, "dtls_connected", label);
    let ready = position(events, "secure_ready", label);
    assert!(
        local < remote && remote < ice && ice < dtls && dtls < ready,
        "{label} ICE progress is out of order: {events:?}"
    );
    let exit = events.last().unwrap();
    assert_eq!(
        exit.name, "worker_exit",
        "{label} log does not end with worker_exit"
    );
    assert_eq!(
        exit.raw,
        format!(
            "{{\"event\":\"worker_exit\",\"t\":{},\"reason\":\"shutdown\"}}",
            exit.t
        )
    );
}

fn read_events(path: &Path) -> Vec<Event> {
    parse_events(&std::fs::read_to_string(path).unwrap())
}

fn position(events: &[Event], name: &str, label: &str) -> usize {
    events
        .iter()
        .position(|event| event.name == name)
        .unwrap_or_else(|| panic!("{label} log has no {name}: {events:?}"))
}

fn json_endpoints(endpoints: &[SocketAddrV4]) -> String {
    let quoted: Vec<String> = endpoints
        .iter()
        .map(|endpoint| format!("\"{endpoint}\""))
        .collect();
    format!("[{}]", quoted.join(","))
}

fn assert_minter_setup_events(events: &[Event], capability: &TestCapability) {
    let addresses = position(events, "addresses", "minter");
    let link_endpoints = position(events, "link_endpoints", "minter");
    let minted = position(events, "link_minted", "minter");
    assert!(addresses < link_endpoints && link_endpoints < minted);
    let line = &events[link_endpoints];
    assert_eq!(
        line.raw,
        format!(
            "{{\"event\":\"link_endpoints\",\"t\":{},\"endpoints\":{}}}",
            line.t,
            json_endpoints(&capability.endpoints)
        )
    );
}

fn assert_join_started(events: &[Event], capability: &TestCapability, label: &str) {
    let started = position(events, "join_started", label);
    let addresses = position(events, "addresses", label);
    let first_bootstrap_line = events
        .iter()
        .position(|event| matches!(event.name.as_str(), "join_endpoint" | "bootstrap_result"))
        .unwrap_or_else(|| panic!("{label} log has no bootstrap lines: {events:?}"));
    assert!(
        started < addresses && addresses < first_bootstrap_line,
        "{label} join setup is out of order: {events:?}"
    );
    let line = &events[started];
    assert_eq!(
        line.raw,
        format!(
            "{{\"event\":\"join_started\",\"t\":{},\"endpoints\":{}}}",
            line.t,
            json_endpoints(&capability.endpoints)
        )
    );
}

fn bootstrap_lines<'a>(events: &'a [Event], label: &str) -> (Vec<&'a Event>, &'a Event) {
    let outcomes = events
        .iter()
        .filter(|event| event.name == "join_endpoint")
        .collect();
    let results: Vec<&Event> = events
        .iter()
        .filter(|event| event.name == "bootstrap_result")
        .collect();
    assert_eq!(results.len(), 1, "{label} bootstrap results: {events:?}");
    (outcomes, results[0])
}

fn assert_joined_events(events: &[Event], capability: &TestCapability) {
    assert_join_started(events, capability, "joiner");
    let (outcomes, result) = bootstrap_lines(events, "joiner");
    let winner = field(&result.raw, "endpoint").trim_matches('"');
    assert_eq!(
        result.raw,
        format!(
            "{{\"event\":\"bootstrap_result\",\"t\":{},\"result\":\"answer\",\"endpoint\":\"{winner}\"}}",
            result.t
        )
    );
    assert!(
        capability
            .endpoints
            .iter()
            .any(|endpoint| endpoint.to_string() == winner),
        "winner {winner} is not a link endpoint"
    );
    assert!(outcomes.len() < capability.endpoints.len());
    for outcome in outcomes {
        let endpoint = field(&outcome.raw, "endpoint").trim_matches('"');
        assert_ne!(endpoint, winner, "the winner also has an outcome line");
        assert!(
            capability
                .endpoints
                .iter()
                .any(|link_endpoint| link_endpoint.to_string() == endpoint)
        );
    }
    let result_at = events
        .iter()
        .position(|event| event.name == "bootstrap_result")
        .unwrap();
    assert!(result_at < position(events, "seat_assigned", "joiner"));
}

fn assert_failed_bootstrap_events(
    events: &[Event],
    capability: &TestCapability,
    label: &str,
    outcome: &str,
    result: &str,
) {
    assert_join_started(events, capability, label);
    let (outcomes, bootstrap_result) = bootstrap_lines(events, label);
    assert_eq!(
        outcomes.len(),
        capability.endpoints.len(),
        "{label} has an endpoint without an outcome: {events:?}"
    );
    for line in outcomes {
        assert_eq!(
            field(&line.raw, "outcome"),
            format!("\"{outcome}\""),
            "{label}: {}",
            line.raw
        );
    }
    assert_eq!(
        bootstrap_result.raw,
        format!(
            "{{\"event\":\"bootstrap_result\",\"t\":{},\"result\":\"{result}\"}}",
            bootstrap_result.t
        )
    );
}

fn connected_t(events: &[Event]) -> u64 {
    events
        .iter()
        .find(|event| event.name == "peer_connected")
        .unwrap()
        .t
}

fn assert_zero_overflows(events: &[Event], label: &str) {
    let stats: Vec<_> = events.iter().filter_map(|event| event.overflows).collect();
    assert!(!stats.is_empty(), "{label} emitted no stats");
    assert!(
        events
            .iter()
            .filter(|event| event.name == "stats")
            .all(|event| event.receive_errors.is_some() && event.send_failures.is_some()),
        "{label} stats lack socket error counters"
    );
    assert!(
        stats
            .iter()
            .all(|&(outbound, playout)| outbound == 0 && playout == 0),
        "{label} reported outbound/playout overflows: {stats:?}"
    );
}

struct SinkAudio {
    samples: Vec<f32>,
    frames: usize,
}

fn read_sink(path: &Path) -> SinkAudio {
    let mut reader = hound::WavReader::open(path).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.channels, 2);
    assert_eq!(spec.sample_rate, RATE);
    assert_eq!(spec.bits_per_sample, 32);
    assert_eq!(spec.sample_format, hound::SampleFormat::Float);
    let frames = reader.duration() as usize;
    let samples = reader.samples::<f32>().map(Result::unwrap).collect();
    SinkAudio { samples, frames }
}

fn assert_duration(audio: &SinkAudio, connected_ms: u64) {
    let connected_frame = connected_ms as usize * RATE as usize / 1000;
    assert!(
        audio.frames >= connected_frame + SOURCE_FRAMES,
        "sink ended before the source timeline"
    );
    assert!(
        audio.frames <= connected_frame + SOURCE_FRAMES + RATE as usize / 2,
        "sink drain was unexpectedly long"
    );
}

#[allow(clippy::too_many_arguments)]
fn assert_ahead_tone(
    audio: &SinkAudio,
    connected_ms: u64,
    peer_hz: f64,
    own_hz: f64,
    peer_fixture: &Path,
    left_response_sq: f64,
    label: &str,
) {
    let anchor = connected_ms as usize * RATE as usize / 1000 + GUARD;
    assert!(
        audio.frames >= anchor + WINDOWS * WINDOW,
        "{label} ended before the tone analysis span"
    );
    let floor = fixture_energy(peer_fixture, peer_hz) * left_response_sq * 0.01;
    let passed = (0..WINDOWS)
        .filter(|&index| {
            let start = anchor + index * WINDOW;
            let left = channel(&audio.samples, start, WINDOW, 0);
            let right = channel(&audio.samples, start, WINDOW, 1);
            let peer_left = goertzel(left, peer_hz, 2);
            let peer_right = goertzel(right, peer_hz, 2);
            let own_left = goertzel(left, own_hz, 2);
            peer_left >= floor
                && peer_left >= own_left * 10.0
                && peer_right > peer_left * 1.2
                && peer_right < peer_left * 4.0
        })
        .count();
    assert!(
        passed >= 9,
        "{label}: only {passed}/{WINDOWS} windows cleared the tone, isolation, and channel-ratio thresholds"
    );
}

fn assert_tail_reached(audio: &SinkAudio, connected_ms: u64) {
    let connected = connected_ms as usize * RATE as usize / 1000;
    let window = RATE as usize / 100;
    let baseline_start = connected + TONE_FRAMES - RATE as usize * 3 / 20;
    let baseline = difference_energy(channel(&audio.samples, baseline_start, window, 0));
    let search_start = connected + TONE_FRAMES - RATE as usize * 3 / 100;
    let step = RATE as usize / 1000;
    let windows = audio.frames.saturating_sub(search_start + window) / step + 1;
    assert!(windows > 0, "sink ended before the tail analysis window");
    let tail = (0..windows)
        .map(|index| {
            difference_energy(channel(
                &audio.samples,
                search_start + index * step,
                window,
                0,
            ))
        })
        .fold(0.0, f64::max);
    assert!(
        tail > baseline.max(1.0e-10) * 4.0 && tail > 1.0e-7,
        "the non-frame-aligned 137-sample tail did not reach the peer: tail={tail} baseline={baseline}"
    );
}

fn channel(samples: &[f32], start_frame: usize, frames: usize, channel: usize) -> &[f32] {
    let start = start_frame * 2 + channel;
    let end = (start_frame + frames) * 2 + channel;
    assert!(
        end <= samples.len(),
        "analysis window exceeds sink duration"
    );
    &samples[start..end]
}

fn difference_energy(interleaved_stride_two: &[f32]) -> f64 {
    interleaved_stride_two
        .iter()
        .step_by(2)
        .map(|&sample| f64::from(sample))
        .scan(None, |previous, sample| {
            let difference = previous.map(|prior| sample - prior).unwrap_or(0.0);
            *previous = Some(sample);
            Some(difference * difference)
        })
        .sum::<f64>()
        / interleaved_stride_two.len().div_ceil(2) as f64
}

fn fixture_energy(path: &Path, hz: f64) -> f64 {
    let mut reader = hound::WavReader::open(path).unwrap();
    assert_eq!(reader.spec().channels, 1);
    let samples: Vec<f32> = reader.samples().map(Result::unwrap).collect();
    goertzel(&samples[GUARD..GUARD + WINDOW], hz, 1)
}

fn goertzel(samples: &[f32], hz: f64, stride: usize) -> f64 {
    let frames = samples.len().div_ceil(stride);
    let omega = 2.0 * std::f64::consts::PI * hz / RATE as f64;
    let coeff = 2.0 * omega.cos();
    let mut first = 0.0;
    let mut second = 0.0;
    for &sample in samples.iter().step_by(stride) {
        let next = f64::from(sample) + coeff * first - second;
        second = first;
        first = next;
    }
    (first * first + second * second - coeff * first * second) / frames.max(1) as f64
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "resonance-direct-e2e-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
