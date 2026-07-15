use std::ffi::OsString;
use std::path::PathBuf;

const USAGE: &str = "Usage: resonance [--input-file FILE]... [--render-to FILE]";
const ERROR_EXIT: i32 = 2;
pub(crate) const MAX_INPUT_FILES: usize = 5;

pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Launch, CliError> {
    let mut args = args.into_iter();
    let mut input_files: Vec<PathBuf> = Vec::new();
    let mut render_to: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        if arg == "--render-to" {
            if render_to.is_some() {
                return Err(CliError::new("Only one --render-to argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --render-to."))?;
            if value == "--render-to" {
                return Err(CliError::new("Missing value for --render-to."));
            }
            render_to = Some(PathBuf::from(value));
        } else if arg == "--input-file" {
            if input_files.len() == MAX_INPUT_FILES {
                return Err(CliError::new(
                    "At most five --input-file arguments are allowed.",
                ));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --input-file."))?;
            if value == "--input-file" {
                return Err(CliError::new("Missing value for --input-file."));
            }
            input_files.push(PathBuf::from(value));
        } else {
            return Err(CliError::new(format!(
                "Unexpected argument '{}'.",
                arg.to_string_lossy()
            )));
        }
    }
    match (input_files.is_empty(), render_to) {
        (true, None) => Ok(Launch::MicOnly),
        (false, None) => Ok(Launch::Playback(input_files)),
        (false, Some(output)) => Ok(Launch::Render {
            input_files,
            output,
        }),
        (true, Some(_)) => Err(CliError::new(
            "--render-to requires at least one --input-file.",
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    MicOnly,
    Playback(Vec<PathBuf>),
    Render {
        input_files: Vec<PathBuf>,
        output: PathBuf,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct CliError {
    reason: String,
}

impl CliError {
    fn new(reason: impl Into<String>) -> CliError {
        CliError {
            reason: reason.into(),
        }
    }

    pub fn report(&self) -> String {
        format!("{}\n{USAGE}", self.reason)
    }

    pub fn code(&self) -> i32 {
        ERROR_EXIT
    }
}

#[cfg(test)]
mod tests {
    use super::{CliError, Launch, parse};
    use std::ffi::OsString;
    use std::path::PathBuf;

    const USAGE: &str = "Usage: resonance [--input-file FILE]... [--render-to FILE]";

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn err(items: &[&str]) -> CliError {
        parse(args(items)).unwrap_err()
    }

    #[test]
    fn no_arguments_selects_mic_only() {
        assert_eq!(parse(args(&[])), Ok(Launch::MicOnly));
    }

    #[test]
    fn input_file_selects_playback_with_native_path() {
        assert_eq!(
            parse(args(&["--input-file", "clips/song.wav"])),
            Ok(Launch::Playback(vec![PathBuf::from("clips/song.wav")]))
        );
    }

    #[test]
    fn two_input_files_accumulate_in_cli_order() {
        assert_eq!(
            parse(args(&[
                "--input-file",
                "alice.wav",
                "--input-file",
                "bob.wav"
            ])),
            Ok(Launch::Playback(vec![
                PathBuf::from("alice.wav"),
                PathBuf::from("bob.wav"),
            ]))
        );
    }

    #[test]
    fn five_input_files_accumulate_in_cli_order() {
        assert_eq!(
            parse(args(&[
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
            ])),
            Ok(Launch::Playback(vec![
                PathBuf::from("a.wav"),
                PathBuf::from("b.wav"),
                PathBuf::from("c.wav"),
                PathBuf::from("d.wav"),
                PathBuf::from("e.wav"),
            ]))
        );
    }

    #[test]
    fn sixth_input_file_reports_at_most_five_with_code_two() {
        let error = err(&[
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
        ]);
        assert_eq!(
            error.report(),
            format!("At most five --input-file arguments are allowed.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn bare_sixth_flag_reports_at_most_five_not_missing_value() {
        let error = err(&[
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
        ]);
        assert_eq!(
            error.report(),
            format!("At most five --input-file arguments are allowed.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn earlier_missing_value_wins_over_the_limit() {
        let error = err(&[
            "--input-file",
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
        ]);
        assert_eq!(
            error.report(),
            format!("Missing value for --input-file.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn missing_value_reports_reason_and_usage_with_code_two() {
        let error = err(&["--input-file"]);
        assert_eq!(
            error.report(),
            format!("Missing value for --input-file.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn repeated_identical_paths_are_allowed() {
        assert_eq!(
            parse(args(&["--input-file", "a.wav", "--input-file", "a.wav"])),
            Ok(Launch::Playback(vec![
                PathBuf::from("a.wav"),
                PathBuf::from("a.wav"),
            ]))
        );
    }

    #[test]
    fn adjacent_input_file_flag_reports_missing_value() {
        let error = err(&["--input-file", "--input-file"]);
        assert_eq!(
            error.report(),
            format!("Missing value for --input-file.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn adjacent_input_file_flag_before_token_reports_missing_value() {
        let error = err(&["--input-file", "--input-file", "b.wav"]);
        assert_eq!(
            error.report(),
            format!("Missing value for --input-file.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn render_to_with_input_files_selects_render() {
        assert_eq!(
            parse(args(&[
                "--input-file",
                "a.wav",
                "--render-to",
                "out.wav",
                "--input-file",
                "b.wav",
            ])),
            Ok(Launch::Render {
                input_files: vec![PathBuf::from("a.wav"), PathBuf::from("b.wav")],
                output: PathBuf::from("out.wav"),
            })
        );
    }

    #[test]
    fn render_to_without_input_files_is_a_usage_error() {
        let error = err(&["--render-to", "out.wav"]);
        assert_eq!(
            error.report(),
            format!("--render-to requires at least one --input-file.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn second_render_to_is_a_usage_error() {
        let error = err(&[
            "--input-file",
            "a.wav",
            "--render-to",
            "out.wav",
            "--render-to",
            "again.wav",
        ]);
        assert_eq!(
            error.report(),
            format!("Only one --render-to argument is allowed.\n{USAGE}")
        );
    }

    #[test]
    fn render_to_missing_value_is_a_usage_error() {
        for items in [
            vec!["--input-file", "a.wav", "--render-to"],
            vec!["--render-to", "--render-to"],
        ] {
            let error = err(&items);
            assert_eq!(
                error.report(),
                format!("Missing value for --render-to.\n{USAGE}")
            );
        }
    }

    #[test]
    fn dash_prefixed_value_is_preserved_as_a_path() {
        assert_eq!(
            parse(args(&["--input-file", "-weird.wav"])),
            Ok(Launch::Playback(vec![PathBuf::from("-weird.wav")]))
        );
    }

    #[test]
    fn unknown_flag_reports_reason_and_usage_with_code_two() {
        let error = err(&["--verbose"]);
        assert_eq!(
            error.report(),
            format!("Unexpected argument '--verbose'.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn positional_argument_reports_reason_and_usage_with_code_two() {
        let error = err(&["song.wav"]);
        assert_eq!(
            error.report(),
            format!("Unexpected argument 'song.wav'.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn extra_argument_after_input_file_is_unexpected() {
        let error = err(&["--input-file", "a.wav", "extra"]);
        assert_eq!(
            error.report(),
            format!("Unexpected argument 'extra'.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    fn playback_path(items: &[OsString]) -> PathBuf {
        match parse(items.to_vec()).unwrap() {
            Launch::Playback(mut paths) => {
                assert_eq!(paths.len(), 1, "expected a single playback path");
                paths.remove(0)
            }
            other => panic!("expected playback launch, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_is_byte_identical_after_parsing_but_renders_lossily() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let raw = b"reson\xffance.wav";
        let arg = OsString::from_vec(raw.to_vec());
        let parsed = playback_path(&[OsString::from("--input-file"), arg]);
        assert_eq!(
            parsed.as_os_str().as_bytes(),
            raw,
            "parsing must preserve the native path byte-for-byte"
        );
        assert!(
            parsed.to_string_lossy().contains('\u{fffd}'),
            "the display rendering of the same path is lossy"
        );
    }

    #[test]
    fn parsed_native_path_opens_the_file_it_names() {
        let dir = std::env::temp_dir().join(format!("resonance-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.wav");
        std::fs::write(&path, b"payload").unwrap();

        let parsed = playback_path(&[OsString::from("--input-file"), path.clone().into()]);
        assert_eq!(parsed, path, "the opener receives the path verbatim");
        assert_eq!(std::fs::read(&parsed).unwrap(), b"payload");

        std::fs::remove_file(&path).unwrap();
    }
}
