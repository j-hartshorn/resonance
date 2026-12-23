use std::ffi::OsString;
use std::path::PathBuf;

const USAGE: &str = "Usage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE) [--reply FILE [--stun HOST:PORT]]";
const ERROR_EXIT: i32 = 2;
pub(crate) const MAX_INPUT_FILES: usize = 5;

pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Launch, CliError> {
    let mut args = args.into_iter();
    let mut input_files: Vec<PathBuf> = Vec::new();
    let mut render_to: Option<PathBuf> = None;
    let mut headless = false;
    let mut source: Option<PathBuf> = None;
    let mut sink: Option<PathBuf> = None;
    let mut events: Option<PathBuf> = None;
    let mut mint_link: Option<PathBuf> = None;
    let mut join_link: Option<PathBuf> = None;
    let mut reply: Option<PathBuf> = None;
    let mut stun: Option<String> = None;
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
        } else if arg == "--headless" {
            if headless {
                return Err(CliError::new("Only one --headless argument is allowed."));
            }
            headless = true;
        } else if arg == "--source" {
            if source.is_some() {
                return Err(CliError::new("Only one --source argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --source."))?;
            if value == "--source" {
                return Err(CliError::new("Missing value for --source."));
            }
            source = Some(PathBuf::from(value));
        } else if arg == "--sink" {
            if sink.is_some() {
                return Err(CliError::new("Only one --sink argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --sink."))?;
            if value == "--sink" {
                return Err(CliError::new("Missing value for --sink."));
            }
            sink = Some(PathBuf::from(value));
        } else if arg == "--events" {
            if events.is_some() {
                return Err(CliError::new("Only one --events argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --events."))?;
            if value == "--events" {
                return Err(CliError::new("Missing value for --events."));
            }
            events = Some(PathBuf::from(value));
        } else if arg == "--mint-link" {
            if mint_link.is_some() {
                return Err(CliError::new("Only one --mint-link argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --mint-link."))?;
            if value == "--mint-link" {
                return Err(CliError::new("Missing value for --mint-link."));
            }
            mint_link = Some(PathBuf::from(value));
        } else if arg == "--join-link" {
            if join_link.is_some() {
                return Err(CliError::new("Only one --join-link argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --join-link."))?;
            if value == "--join-link" {
                return Err(CliError::new("Missing value for --join-link."));
            }
            join_link = Some(PathBuf::from(value));
        } else if arg == "--reply" {
            if reply.is_some() {
                return Err(CliError::new("Only one --reply argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --reply."))?;
            if value == "--reply" {
                return Err(CliError::new("Missing value for --reply."));
            }
            reply = Some(PathBuf::from(value));
        } else if arg == "--stun" {
            if stun.is_some() {
                return Err(CliError::new("Only one --stun argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --stun."))?;
            if value == "--stun" {
                return Err(CliError::new("Missing value for --stun."));
            }
            stun = Some(value.to_string_lossy().into_owned());
        } else {
            return Err(CliError::new(format!(
                "Unexpected argument '{}'.",
                arg.to_string_lossy()
            )));
        }
    }
    if !headless {
        if source.is_some() {
            return Err(CliError::new("--source requires --headless."));
        }
        if sink.is_some() {
            return Err(CliError::new("--sink requires --headless."));
        }
        if events.is_some() {
            return Err(CliError::new("--events requires --headless."));
        }
        if mint_link.is_some() {
            return Err(CliError::new("--mint-link requires --headless."));
        }
        if join_link.is_some() {
            return Err(CliError::new("--join-link requires --headless."));
        }
        if reply.is_some() {
            return Err(CliError::new("--reply requires --headless."));
        }
    }
    if stun.is_some() && reply.is_none() {
        return Err(CliError::new("--stun requires --reply."));
    }
    if mint_link.is_some() && join_link.is_some() {
        return Err(CliError::new(
            "--mint-link and --join-link are mutually exclusive.",
        ));
    }
    let file_present = !input_files.is_empty() || render_to.is_some();
    let direct_mode = mint_link
        .map(DirectMode::Mint)
        .or_else(|| join_link.map(DirectMode::Join));
    if let Some(mode) = direct_mode {
        if file_present {
            return Err(CliError::new(
                "Direct headless mode cannot be combined with --input-file or --render-to.",
            ));
        }
        return source
            .map(|source| Launch::DirectHeadless {
                source,
                sink,
                events,
                mode,
                reply,
                stun,
            })
            .ok_or_else(|| CliError::new("--headless requires --source."));
    }
    if headless {
        return Err(CliError::new(
            "--headless requires --mint-link or --join-link.",
        ));
    }
    match (input_files.is_empty(), render_to) {
        (true, None) => Ok(Launch::Call),
        (false, None) => Err(CliError::new("--input-file requires --render-to.")),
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
pub enum DirectMode {
    Mint(PathBuf),
    Join(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    Call,
    Render {
        input_files: Vec<PathBuf>,
        output: PathBuf,
    },
    DirectHeadless {
        source: PathBuf,
        sink: Option<PathBuf>,
        events: Option<PathBuf>,
        mode: DirectMode,
        reply: Option<PathBuf>,
        stun: Option<String>,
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

    const USAGE: &str = "Usage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --headless --source FILE [--sink FILE] [--events FILE] (--mint-link FILE | --join-link FILE) [--reply FILE [--stun HOST:PORT]]";

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn err(items: &[&str]) -> CliError {
        parse(args(items)).unwrap_err()
    }

    #[test]
    fn no_arguments_selects_call() {
        assert_eq!(parse(args(&[])), Ok(Launch::Call));
    }

    #[test]
    fn input_file_without_render_to_is_a_usage_error() {
        let error = err(&["--input-file", "clips/song.wav"]);
        assert_eq!(
            error.report(),
            format!("--input-file requires --render-to.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn two_input_files_accumulate_in_cli_order() {
        assert_eq!(
            parse(args(&[
                "--input-file",
                "alice.wav",
                "--input-file",
                "bob.wav",
                "--render-to",
                "out.wav",
            ])),
            Ok(Launch::Render {
                input_files: vec![PathBuf::from("alice.wav"), PathBuf::from("bob.wav")],
                output: PathBuf::from("out.wav"),
            })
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
                "--render-to",
                "out.wav",
            ])),
            Ok(Launch::Render {
                input_files: vec![
                    PathBuf::from("a.wav"),
                    PathBuf::from("b.wav"),
                    PathBuf::from("c.wav"),
                    PathBuf::from("d.wav"),
                    PathBuf::from("e.wav"),
                ],
                output: PathBuf::from("out.wav"),
            })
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
            parse(args(&[
                "--input-file",
                "a.wav",
                "--input-file",
                "a.wav",
                "--render-to",
                "out.wav",
            ])),
            Ok(Launch::Render {
                input_files: vec![PathBuf::from("a.wav"), PathBuf::from("a.wav")],
                output: PathBuf::from("out.wav"),
            })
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
            parse(args(&[
                "--input-file",
                "-weird.wav",
                "--render-to",
                "out.wav",
            ])),
            Ok(Launch::Render {
                input_files: vec![PathBuf::from("-weird.wav")],
                output: PathBuf::from("out.wav"),
            })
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

    fn render_input_path(items: &[OsString]) -> PathBuf {
        match parse(items.to_vec()).unwrap() {
            Launch::Render {
                mut input_files, ..
            } => {
                assert_eq!(input_files.len(), 1, "expected a single input path");
                input_files.remove(0)
            }
            other => panic!("expected render launch, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_is_byte_identical_after_parsing_but_renders_lossily() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let raw = b"reson\xffance.wav";
        let arg = OsString::from_vec(raw.to_vec());
        let parsed = render_input_path(&[
            OsString::from("--input-file"),
            arg,
            OsString::from("--render-to"),
            OsString::from("out.wav"),
        ]);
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

        let parsed = render_input_path(&[
            OsString::from("--input-file"),
            path.clone().into(),
            OsString::from("--render-to"),
            OsString::from("out.wav"),
        ]);
        assert_eq!(parsed, path, "the opener receives the path verbatim");
        assert_eq!(std::fs::read(&parsed).unwrap(), b"payload");

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn headless_without_secure_mode_names_the_requirement() {
        let error = err(&["--headless", "--source", "f.wav"]);
        assert_eq!(
            error.report(),
            format!("--headless requires --mint-link or --join-link.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn headless_without_source_is_a_usage_error() {
        let error = err(&["--headless", "--mint-link", "link"]);
        assert_eq!(
            error.report(),
            format!("--headless requires --source.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn source_requires_headless() {
        let error = err(&["--source", "f.wav"]);
        assert_eq!(
            error.report(),
            format!("--source requires --headless.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn sink_requires_headless() {
        let error = err(&["--sink", "out.wav"]);
        assert_eq!(
            error.report(),
            format!("--sink requires --headless.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn events_requires_headless() {
        let error = err(&["--events", "log.jsonl"]);
        assert_eq!(
            error.report(),
            format!("--events requires --headless.\n{USAGE}")
        );
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn source_missing_value_is_a_usage_error() {
        let context = ["--headless", "--mint-link", "link"];
        for tail in [vec!["--source"], vec!["--source", "--source"]] {
            let mut items = context.to_vec();
            items.extend(tail);
            let error = err(&items);
            assert_eq!(
                error.report(),
                format!("Missing value for --source.\n{USAGE}")
            );
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn sink_missing_value_is_a_usage_error() {
        let context = ["--headless", "--source", "f.wav", "--mint-link", "link"];
        for tail in [vec!["--sink"], vec!["--sink", "--sink"]] {
            let mut items = context.to_vec();
            items.extend(tail);
            let error = err(&items);
            assert_eq!(
                error.report(),
                format!("Missing value for --sink.\n{USAGE}")
            );
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn events_missing_value_is_a_usage_error() {
        let context = ["--headless", "--source", "f.wav", "--mint-link", "link"];
        for tail in [vec!["--events"], vec!["--events", "--events"]] {
            let mut items = context.to_vec();
            items.extend(tail);
            let error = err(&items);
            assert_eq!(
                error.report(),
                format!("Missing value for --events.\n{USAGE}")
            );
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn second_headless_is_a_usage_error() {
        let error = err(&[
            "--headless",
            "--headless",
            "--source",
            "f.wav",
            "--mint-link",
            "link",
        ]);
        assert_eq!(
            error.report(),
            format!("Only one --headless argument is allowed.\n{USAGE}")
        );
    }

    #[test]
    fn second_source_is_a_usage_error() {
        let error = err(&[
            "--headless",
            "--source",
            "a.wav",
            "--source",
            "b.wav",
            "--mint-link",
            "link",
        ]);
        assert_eq!(
            error.report(),
            format!("Only one --source argument is allowed.\n{USAGE}")
        );
    }

    #[test]
    fn second_sink_is_a_usage_error() {
        let error = err(&[
            "--headless",
            "--source",
            "a.wav",
            "--sink",
            "one.wav",
            "--sink",
            "two.wav",
            "--mint-link",
            "link",
        ]);
        assert_eq!(
            error.report(),
            format!("Only one --sink argument is allowed.\n{USAGE}")
        );
    }

    #[test]
    fn second_events_is_a_usage_error() {
        let error = err(&[
            "--headless",
            "--source",
            "a.wav",
            "--events",
            "one.jsonl",
            "--events",
            "two.jsonl",
            "--mint-link",
            "link",
        ]);
        assert_eq!(
            error.report(),
            format!("Only one --events argument is allowed.\n{USAGE}")
        );
    }

    #[test]
    fn direct_headless_mint_and_join_use_native_link_paths() {
        assert_eq!(
            parse(args(&[
                "--headless",
                "--source",
                "in.wav",
                "--sink",
                "out.wav",
                "--events",
                "events.jsonl",
                "--mint-link",
                "links/room",
            ])),
            Ok(Launch::DirectHeadless {
                source: PathBuf::from("in.wav"),
                sink: Some(PathBuf::from("out.wav")),
                events: Some(PathBuf::from("events.jsonl")),
                mode: super::DirectMode::Mint(PathBuf::from("links/room")),
                reply: None,
                stun: None,
            })
        );
        assert_eq!(
            parse(args(&[
                "--headless",
                "--source",
                "in.wav",
                "--join-link",
                "links/room",
            ])),
            Ok(Launch::DirectHeadless {
                source: PathBuf::from("in.wav"),
                sink: None,
                events: None,
                mode: super::DirectMode::Join(PathBuf::from("links/room")),
                reply: None,
                stun: None,
            })
        );
    }

    #[test]
    fn direct_link_flags_are_mutually_exclusive_and_require_headless_source() {
        for (items, reason) in [
            (
                vec![
                    "--headless",
                    "--source",
                    "in.wav",
                    "--mint-link",
                    "a",
                    "--join-link",
                    "b",
                ],
                "--mint-link and --join-link are mutually exclusive.",
            ),
            (vec!["--mint-link", "a"], "--mint-link requires --headless."),
            (vec!["--join-link", "a"], "--join-link requires --headless."),
            (
                vec!["--headless", "--mint-link", "a"],
                "--headless requires --source.",
            ),
            (
                vec!["--headless", "--join-link", "a"],
                "--headless requires --source.",
            ),
        ] {
            let error = err(&items);
            assert_eq!(error.report(), format!("{reason}\n{USAGE}"));
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn direct_headless_rejects_offline_flags() {
        for link_flag in ["--mint-link", "--join-link"] {
            let base = ["--headless", "--source", "in.wav", link_flag, "link"];
            for extra in [
                vec!["--input-file", "other.wav"],
                vec!["--render-to", "out.wav"],
            ] {
                let mut items = base.to_vec();
                items.extend(extra);
                let error = err(&items);
                assert_eq!(
                    error.report(),
                    format!(
                        "Direct headless mode cannot be combined with --input-file or --render-to.\n{USAGE}"
                    )
                );
                assert_eq!(error.code(), 2);
            }
        }
    }

    #[test]
    fn direct_link_duplicate_and_missing_values_are_usage_errors() {
        for (items, reason) in [
            (
                vec!["--headless", "--source", "in.wav", "--mint-link"],
                "Missing value for --mint-link.",
            ),
            (
                vec![
                    "--headless",
                    "--source",
                    "in.wav",
                    "--mint-link",
                    "--mint-link",
                ],
                "Missing value for --mint-link.",
            ),
            (
                vec!["--headless", "--source", "in.wav", "--join-link"],
                "Missing value for --join-link.",
            ),
            (
                vec![
                    "--headless",
                    "--source",
                    "in.wav",
                    "--join-link",
                    "--join-link",
                ],
                "Missing value for --join-link.",
            ),
            (
                vec![
                    "--headless",
                    "--source",
                    "in.wav",
                    "--mint-link",
                    "a",
                    "--mint-link",
                    "b",
                ],
                "Only one --mint-link argument is allowed.",
            ),
            (
                vec![
                    "--headless",
                    "--source",
                    "in.wav",
                    "--join-link",
                    "a",
                    "--join-link",
                    "b",
                ],
                "Only one --join-link argument is allowed.",
            ),
        ] {
            let error = err(&items);
            assert_eq!(error.report(), format!("{reason}\n{USAGE}"));
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn reply_and_stun_are_carried_by_direct_headless_mode() {
        let base = [
            "--headless",
            "--source",
            "a.wav",
            "--join-link",
            "room",
            "--reply",
            "code",
        ];
        let Ok(Launch::DirectHeadless { reply, stun, .. }) = parse(args(&base)) else {
            panic!("direct headless expected")
        };
        assert_eq!((reply, stun), (Some(PathBuf::from("code")), None));
        let Ok(Launch::DirectHeadless { stun, .. }) =
            parse(args(&[&base[..], &["--stun", "10.0.0.1:3478"]].concat()))
        else {
            panic!("direct headless expected")
        };
        assert_eq!(stun.as_deref(), Some("10.0.0.1:3478"));
    }

    #[test]
    fn misplaced_reply_and_stun_are_usage_errors() {
        for (items, reason) in [
            (&["--reply", "code"][..], "--reply requires --headless."),
            (&["--reply"][..], "Missing value for --reply."),
            (
                &[
                    "--headless",
                    "--source",
                    "a",
                    "--mint-link",
                    "b",
                    "--stun",
                    "c:1",
                ][..],
                "--stun requires --reply.",
            ),
        ] {
            assert_eq!(err(items).report(), format!("{reason}\n{USAGE}"));
        }
    }
}
