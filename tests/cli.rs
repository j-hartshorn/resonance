use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("resonance_cli_{test}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_noise_wav(path: &Path, silence_s: f32, burst_s: f32, total_s: f32) {
    const RATE: u32 = 48_000;
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    let mut state: u32 = 0x2545_F491;
    for frame in 0..(total_s * RATE as f32) as u32 {
        let t = frame as f32 / RATE as f32;
        let sample = if t >= silence_s && t < silence_s + burst_s {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f32 / (1 << 24) as f32 * 0.6 - 0.3
        } else {
            0.0
        };
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();
}

fn channel_energies(samples: &[f32], from_s: f32, to_s: f32) -> (f64, f64) {
    const RATE: usize = 48_000;
    let from = (from_s * RATE as f32) as usize * 2;
    let to = (to_s * RATE as f32) as usize * 2;
    let window = &samples[from..to.min(samples.len())];
    let left = window
        .iter()
        .step_by(2)
        .map(|&s| f64::from(s) * f64::from(s))
        .sum();
    let right = window
        .iter()
        .skip(1)
        .step_by(2)
        .map(|&s| f64::from(s) * f64::from(s))
        .sum();
    (left, right)
}

#[test]
fn render_to_spatialises_voices_without_a_device() {
    let dir = temp_dir("render_e2e");
    let alice = dir.join("alice.wav");
    let bob = dir.join("bob.wav");
    let out = dir.join("out.wav");
    write_noise_wav(&alice, 0.0, 0.2, 0.2);
    write_noise_wav(&bob, 0.6, 0.2, 0.8);

    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args([
            "--input-file",
            alice.to_str().unwrap(),
            "--input-file",
            bob.to_str().unwrap(),
            "--render-to",
            out.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run resonance");
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());

    let mut reader = hound::WavReader::open(&out).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.channels, 2);
    assert_eq!(spec.sample_rate, 48_000);
    assert_eq!(spec.sample_format, hound::SampleFormat::Float);
    const IR_FRAMES: u32 = 16_384;
    let longest = (0.8 * 48_000.0) as u32;
    assert_eq!(reader.duration(), longest + IR_FRAMES - 1);

    let samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
    let ceiling = 0.8913f32;
    assert!(samples.iter().all(|s| s.abs() <= ceiling));

    let (alice_left, alice_right) = channel_energies(&samples, 0.0, 0.25);
    assert!(
        alice_right > 2.0 * alice_left,
        "the first voice sits at R30\u{b0}: left {alice_left}, right {alice_right}"
    );
    let (bob_left, bob_right) = channel_energies(&samples, 0.6, 0.85);
    assert!(
        bob_left > 2.0 * bob_right,
        "the second voice sits at L30\u{b0}: left {bob_left}, right {bob_right}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn render_to_reports_a_missing_input_file_with_exit_one() {
    let dir = temp_dir("render_missing");
    let missing = dir.join("missing.wav");
    let out = dir.join("out.wav");

    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args([
            "--input-file",
            missing.to_str().unwrap(),
            "--render-to",
            out.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run resonance");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(&format!(
            "Could not read input file '{}': ",
            missing.to_string_lossy()
        )),
        "unexpected stderr: {stderr}"
    );
    assert!(!out.exists());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn input_file_without_render_to_is_a_usage_error_before_audio_startup() {
    let dir = temp_dir("input_requires_render");
    let missing = dir.join("missing.wav");
    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .arg("--input-file")
        .arg(&missing)
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "--input-file requires --render-to.\nUsage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --port PORT --peer ADDR:PORT --headless --source FILE [--sink FILE] [--events FILE] [--seat N]\n       resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE)\n"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn adjacent_input_file_flag_is_a_usage_error_before_audio_startup() {
    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args(["--input-file", "--input-file"])
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Missing value for --input-file."),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn sixth_input_file_flag_is_a_usage_error_before_audio_startup() {
    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args([
            "--input-file",
            "a.wav",
            "--input-file",
            "b.wav",
            "--input-file",
            "c.wav",
            "--input-file",
            "d.wav",
            "--input-file",
            "e.wav",
            "--input-file",
            "f.wav",
        ])
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "At most five --input-file arguments are allowed.\nUsage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --port PORT --peer ADDR:PORT --headless --source FILE [--sink FILE] [--events FILE] [--seat N]\n       resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE)\n"
    );
}

#[test]
fn raw_tui_grammar_with_input_file_is_rejected_before_audio_startup() {
    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args([
            "--port",
            "7001",
            "--peer",
            "127.0.0.1:7002",
            "--input-file",
            "a.wav",
        ])
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "--port and --peer require --headless.\nUsage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --port PORT --peer ADDR:PORT --headless --source FILE [--sink FILE] [--events FILE] [--seat N]\n       resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE)\n"
    );
}

#[test]
fn raw_interactive_tui_grammar_is_rejected_before_audio_startup() {
    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args(["--port", "7001", "--peer", "127.0.0.1:7002"])
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "--port and --peer require --headless.\nUsage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --port PORT --peer ADDR:PORT --headless --source FILE [--sink FILE] [--events FILE] [--seat N]\n       resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE)\n"
    );
}

#[test]
fn headless_without_source_is_a_usage_error_before_audio_startup() {
    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args(["--port", "7001", "--peer", "127.0.0.1:7002", "--headless"])
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "--headless requires --source.\nUsage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --port PORT --peer ADDR:PORT --headless --source FILE [--sink FILE] [--events FILE] [--seat N]\n       resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE)\n"
    );
}

#[test]
fn direct_headless_conflict_is_a_usage_error_before_setup() {
    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args([
            "--headless",
            "--source",
            "in.wav",
            "--mint-link",
            "mint.link",
            "--join-link",
            "join.link",
        ])
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("--mint-link and --join-link are mutually exclusive.\n"));
}

#[test]
fn direct_join_missing_link_exits_one_without_audio_hardware() {
    let dir = temp_dir("direct_missing_link");
    let source = dir.join("source.wav");
    let missing = dir.join("missing.link");
    write_noise_wav(&source, 0.0, 0.01, 0.01);

    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .arg("--headless")
        .arg("--source")
        .arg(&source)
        .arg("--join-link")
        .arg(&missing)
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Could not join the direct link"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        !stderr.contains("device"),
        "direct mode touched audio hardware: {stderr}"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn headless_missing_source_file_exits_one_naming_the_file_without_device_or_socket() {
    let missing = "/nonexistent/resonance-headless-source.wav";
    let output = Command::new(env!("CARGO_BIN_EXE_resonance"))
        .args([
            "--port",
            "7001",
            "--peer",
            "127.0.0.1:7002",
            "--headless",
            "--source",
            missing,
        ])
        .output()
        .expect("failed to run resonance");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(missing),
        "stderr must name the file: {stderr}"
    );
    assert!(
        !stderr.contains("socket") && !stderr.contains("bind") && !stderr.contains("device"),
        "the source error must precede any socket or device: {stderr}"
    );
}
