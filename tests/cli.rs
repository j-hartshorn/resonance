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
        stderr.contains("--input-file may be specified only once."),
        "unexpected stderr: {stderr}"
    );
}
