use std::ffi::OsString;
use std::path::PathBuf;

const USAGE: &str = "Usage: resonance [--input-file FILE]";
const ERROR_EXIT: i32 = 2;

pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Launch, CliError> {
    let mut args = args.into_iter();
    let mut input_file: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        if arg == "--input-file" {
            if input_file.is_some() {
                return Err(CliError::new("--input-file may be specified only once."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --input-file."))?;
            if value == "--input-file" {
                return Err(CliError::new("--input-file may be specified only once."));
            }
            input_file = Some(PathBuf::from(value));
        } else {
            return Err(CliError::new(format!(
                "Unexpected argument '{}'.",
                arg.to_string_lossy()
            )));
        }
    }
    match input_file {
        Some(path) => Ok(Launch::Playback(path)),
        None => Ok(Launch::MicOnly),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    MicOnly,
    Playback(PathBuf),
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

    const USAGE: &str = "Usage: resonance [--input-file FILE]";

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
            Ok(Launch::Playback(PathBuf::from("clips/song.wav")))
        );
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
    fn duplicate_flag_reports_reason_and_usage_with_code_two() {
        let error = err(&["--input-file", "a.wav", "--input-file", "b.wav"]);
        assert_eq!(
            error.report(),
            format!("--input-file may be specified only once.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn adjacent_input_file_flag_is_rejected_as_duplicate() {
        let error = err(&["--input-file", "--input-file"]);
        assert_eq!(
            error.report(),
            format!("--input-file may be specified only once.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn adjacent_input_file_flag_before_token_is_rejected_as_duplicate() {
        let error = err(&["--input-file", "--input-file", "b.wav"]);
        assert_eq!(
            error.report(),
            format!("--input-file may be specified only once.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn dash_prefixed_value_is_preserved_as_a_path() {
        assert_eq!(
            parse(args(&["--input-file", "-weird.wav"])),
            Ok(Launch::Playback(PathBuf::from("-weird.wav")))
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
            Launch::Playback(path) => path,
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
