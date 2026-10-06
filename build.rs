use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs");
    let Ok(output) = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
    else {
        return;
    };
    let commit = String::from_utf8_lossy(&output.stdout);
    let commit = commit.trim();
    // The commit is written unescaped into JSON session logs.
    if output.status.success()
        && !commit.is_empty()
        && commit.bytes().all(|b| b.is_ascii_hexdigit())
    {
        println!("cargo:rustc-env=RESONANCE_GIT_COMMIT={commit}");
    }
}
