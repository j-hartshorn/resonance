use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;

const USAGE: &str = "Usage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --port PORT --peer ADDR:PORT";
const ERROR_EXIT: i32 = 2;
pub(crate) const MAX_INPUT_FILES: usize = 5;

pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Launch, CliError> {
    let mut args = args.into_iter();
    let mut input_files: Vec<PathBuf> = Vec::new();
    let mut render_to: Option<PathBuf> = None;
    let mut port: Option<u16> = None;
    let mut peer: Option<SocketAddr> = None;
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
        } else if arg == "--port" {
            if port.is_some() {
                return Err(CliError::new("Only one --port argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --port."))?;
            if value == "--port" {
                return Err(CliError::new("Missing value for --port."));
            }
            port = Some(
                value
                    .to_str()
                    .and_then(|text| text.parse::<u16>().ok())
                    .filter(|&n| n != 0)
                    .ok_or_else(|| CliError::new("--port must be a number between 1 and 65535."))?,
            );
        } else if arg == "--peer" {
            if peer.is_some() {
                return Err(CliError::new("Only one --peer argument is allowed."));
            }
            let value = args
                .next()
                .ok_or_else(|| CliError::new("Missing value for --peer."))?;
            if value == "--peer" {
                return Err(CliError::new("Missing value for --peer."));
            }
            peer = Some(
                value
                    .to_str()
                    .and_then(|text| text.parse::<SocketAddr>().ok())
                    .ok_or_else(|| {
                        CliError::new(
                            "--peer must be an address like 127.0.0.1:7002 or [::1]:7002.",
                        )
                    })?,
            );
        } else {
            return Err(CliError::new(format!(
                "Unexpected argument '{}'.",
                arg.to_string_lossy()
            )));
        }
    }
    let file_present = !input_files.is_empty() || render_to.is_some();
    match (port, peer) {
        (Some(port), Some(peer)) => {
            if file_present {
                Err(CliError::new(
                    "Network mode cannot be combined with --input-file or --render-to.",
                ))
            } else {
                Ok(Launch::Network { port, peer })
            }
        }
        (Some(_), None) => Err(CliError::new("--port requires --peer.")),
        (None, Some(_)) => Err(CliError::new("--peer requires --port.")),
        (None, None) => match (input_files.is_empty(), render_to) {
            (true, None) => Ok(Launch::MicOnly),
            (false, None) => Ok(Launch::Playback(input_files)),
            (false, Some(output)) => Ok(Launch::Render {
                input_files,
                output,
            }),
            (true, Some(_)) => Err(CliError::new(
                "--render-to requires at least one --input-file.",
            )),
        },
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
    Network {
        port: u16,
        peer: SocketAddr,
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

    const USAGE: &str = "Usage: resonance [--input-file FILE]... [--render-to FILE]\n       resonance --port PORT --peer ADDR:PORT";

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

    #[test]
    fn port_and_peer_select_network_over_ipv4() {
        assert_eq!(
            parse(args(&["--port", "7001", "--peer", "127.0.0.1:7002"])),
            Ok(Launch::Network {
                port: 7001,
                peer: "127.0.0.1:7002".parse().unwrap(),
            })
        );
    }

    #[test]
    fn port_and_peer_select_network_over_ipv6() {
        assert_eq!(
            parse(args(&["--port", "7001", "--peer", "[::1]:7002"])),
            Ok(Launch::Network {
                port: 7001,
                peer: "[::1]:7002".parse().unwrap(),
            })
        );
    }

    #[test]
    fn port_without_peer_is_a_usage_error() {
        let error = err(&["--port", "7001"]);
        assert_eq!(error.report(), format!("--port requires --peer.\n{USAGE}"));
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn peer_without_port_is_a_usage_error() {
        let error = err(&["--peer", "127.0.0.1:7002"]);
        assert_eq!(error.report(), format!("--peer requires --port.\n{USAGE}"));
        assert_eq!(error.code(), 2);
    }

    #[test]
    fn port_missing_value_is_a_usage_error() {
        for items in [vec!["--port"], vec!["--port", "--port"]] {
            let error = err(&items);
            assert_eq!(
                error.report(),
                format!("Missing value for --port.\n{USAGE}")
            );
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn peer_missing_value_is_a_usage_error() {
        for items in [vec!["--peer"], vec!["--peer", "--peer"]] {
            let error = err(&items);
            assert_eq!(
                error.report(),
                format!("Missing value for --peer.\n{USAGE}")
            );
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn second_port_is_a_usage_error() {
        let error = err(&[
            "--port",
            "7001",
            "--peer",
            "127.0.0.1:7002",
            "--port",
            "7003",
        ]);
        assert_eq!(
            error.report(),
            format!("Only one --port argument is allowed.\n{USAGE}")
        );
    }

    #[test]
    fn second_peer_is_a_usage_error() {
        let error = err(&[
            "--port",
            "7001",
            "--peer",
            "127.0.0.1:7002",
            "--peer",
            "127.0.0.1:7003",
        ]);
        assert_eq!(
            error.report(),
            format!("Only one --peer argument is allowed.\n{USAGE}")
        );
    }

    #[test]
    fn zero_out_of_range_and_non_numeric_ports_are_usage_errors() {
        for port in ["0", "70000", "abc"] {
            let error = err(&["--port", port, "--peer", "127.0.0.1:7002"]);
            assert_eq!(
                error.report(),
                format!("--port must be a number between 1 and 65535.\n{USAGE}")
            );
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn unparseable_peer_is_a_usage_error() {
        for peer in ["localhost", "garbage"] {
            let error = err(&["--port", "7001", "--peer", peer]);
            assert_eq!(
                error.report(),
                format!("--peer must be an address like 127.0.0.1:7002 or [::1]:7002.\n{USAGE}")
            );
            assert_eq!(error.code(), 2);
        }
    }

    #[test]
    fn network_flags_conflict_with_input_file_in_either_order() {
        let reason = "Network mode cannot be combined with --input-file or --render-to.";
        let network_first = err(&[
            "--port",
            "7001",
            "--peer",
            "127.0.0.1:7002",
            "--input-file",
            "a.wav",
        ]);
        assert_eq!(network_first.report(), format!("{reason}\n{USAGE}"));
        let file_first = err(&[
            "--input-file",
            "a.wav",
            "--port",
            "7001",
            "--peer",
            "127.0.0.1:7002",
        ]);
        assert_eq!(file_first.report(), format!("{reason}\n{USAGE}"));
    }

    #[test]
    fn network_flags_conflict_with_render_to() {
        let error = err(&[
            "--render-to",
            "out.wav",
            "--port",
            "7001",
            "--peer",
            "127.0.0.1:7002",
        ]);
        assert_eq!(
            error.report(),
            format!("Network mode cannot be combined with --input-file or --render-to.\n{USAGE}")
        );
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
