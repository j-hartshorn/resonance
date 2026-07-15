use std::process::Command;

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
        "At most five --input-file arguments are allowed.\nUsage: resonance [--input-file FILE]... [--render-to FILE]\n"
    );
}
