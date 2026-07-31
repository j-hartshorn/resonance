use std::f32::consts::TAU;
use std::io::Read;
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

static SERIAL: Mutex<()> = Mutex::new(());

#[test]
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

    let log_a = parse_events(&std::fs::read_to_string(&events_a).unwrap());
    let log_b = parse_events(&std::fs::read_to_string(&events_b).unwrap());
    assert_minter_events(&log_a);
    assert_ready_events(&log_a, 0);
    assert_ready_events(&log_b, 1);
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
            Event {
                raw: line.to_owned(),
                name,
                t,
                seat,
                overflows,
            }
        })
        .collect()
}

fn field<'a>(line: &'a str, name: &str) -> &'a str {
    let key = format!("\"{name}\":");
    let rest = line.split_once(&key).unwrap().1;
    rest.split([',', '}']).next().unwrap()
}

fn assert_minter_events(events: &[Event]) {
    let minted = events
        .iter()
        .find(|event| event.name == "link_minted")
        .unwrap();
    assert_eq!(
        minted.raw,
        format!("{{\"event\":\"link_minted\",\"t\":{}}}", minted.t)
    );
    assert_eq!(events[0].name, "link_minted");
}

fn assert_ready_events(events: &[Event], seat: u8) {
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
    for pair in events.windows(2) {
        assert!(pair[0].t <= pair[1].t, "event time moved backwards");
    }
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
