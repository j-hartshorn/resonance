use std::fmt::Display;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, BufWriter};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::net::direct::{
    BootstrapError, BootstrapResult, Diagnostic, DirectCounters, DirectStatus, EndpointOutcome,
    IceState, RejectReason, ReplyError, SocketKind, Stamped, WorkerError, WorkerErrorCategory,
    WorkerExit,
};

pub(crate) const GIT_COMMIT: Option<&str> = option_env!("RESONANCE_GIT_COMMIT");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionMode {
    Tui,
    Headless,
}

impl SessionMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Headless => "headless",
        }
    }
}

pub(crate) fn create_log(path: &Path) -> io::Result<BufWriter<File>> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(BufWriter::new(file))
}

pub(crate) fn create_default_log(dir: &Path) -> io::Result<BufWriter<File>> {
    let name = format!(
        "resonance-{}-{}.jsonl",
        unix_duration(SystemTime::now()).as_secs(),
        std::process::id()
    );
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(name))
        .map(BufWriter::new)
}

pub(crate) fn open_best_effort<F: FnMut(&io::Error)>(
    dir: &Path,
    mut warn: F,
) -> BestEffort<BufWriter<File>, F> {
    match create_default_log(dir) {
        Ok(out) => BestEffort::new(out, warn),
        Err(error) => {
            warn(&error);
            BestEffort { out: None, warn }
        }
    }
}

fn unix_duration(wall_clock: SystemTime) -> Duration {
    wall_clock.duration_since(UNIX_EPOCH).unwrap_or_default()
}

pub(crate) struct BestEffort<W, F> {
    out: Option<W>,
    warn: F,
}

impl<W: io::Write, F: FnMut(&io::Error)> BestEffort<W, F> {
    pub(crate) fn new(out: W, warn: F) -> Self {
        Self {
            out: Some(out),
            warn,
        }
    }
}

impl<W: io::Write, F: FnMut(&io::Error)> io::Write for BestEffort<W, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(out) = self.out.as_mut()
            && let Err(error) = out.write_all(bytes)
        {
            self.out = None;
            (self.warn)(&error);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(out) = self.out.as_mut()
            && let Err(error) = out.flush()
        {
            self.out = None;
            (self.warn)(&error);
        }
        Ok(())
    }
}

pub(crate) struct EventWriter<W: io::Write> {
    start: Instant,
    out: W,
}

impl<W: io::Write> EventWriter<W> {
    pub(crate) fn new(start: Instant, out: W) -> Self {
        Self { start, out }
    }

    pub(crate) fn session_start(
        &mut self,
        now: Instant,
        wall_clock: SystemTime,
        mode: SessionMode,
        commit: Option<&str>,
    ) -> io::Result<()> {
        let commit = commit
            .map(|commit| format!(",\"commit\":\"{commit}\""))
            .unwrap_or_default();
        writeln!(
            self.out,
            "{{\"event\":\"session_start\",\"t\":{},\"unix_ms\":{},\"version\":\"{}\"{commit},\"os\":\"{}\",\"mode\":\"{}\"}}",
            self.millis(now),
            unix_duration(wall_clock).as_millis(),
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            mode.as_str()
        )
    }

    pub(crate) fn status(&mut self, now: Instant, status: DirectStatus) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"status\",\"t\":{},\"status\":\"{}\"}}",
            self.millis(now),
            status_name(status)
        )
    }

    pub(crate) fn link_minted(&mut self, now: Instant) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"link_minted\",\"t\":{}}}",
            self.millis(now)
        )
    }

    pub(crate) fn seat_assigned(&mut self, now: Instant, seat: u8) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"seat_assigned\",\"t\":{},\"seat\":{seat}}}",
            self.millis(now)
        )
    }

    pub(crate) fn peer_connected(&mut self, now: Instant) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"peer_connected\",\"t\":{}}}",
            self.millis(now)
        )
    }

    pub(crate) fn peer_lost(&mut self, now: Instant) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"peer_lost\",\"t\":{}}}",
            self.millis(now)
        )
    }

    pub(crate) fn peer_muted(&mut self, now: Instant, muted: bool) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"peer_muted\",\"t\":{},\"muted\":{muted}}}",
            self.millis(now)
        )
    }

    pub(crate) fn stats(&mut self, now: Instant, counters: DirectCounters) -> io::Result<()> {
        let DirectCounters {
            underruns,
            outbound_overflows,
            playout_overflows,
            receive_errors,
            send_failures,
            concealed,
            playout_delay_ms,
        } = counters;
        writeln!(
            self.out,
            "{{\"event\":\"stats\",\"t\":{},\"underruns\":{underruns},\"outbound_overflows\":{outbound_overflows},\"playout_overflows\":{playout_overflows},\"receive_errors\":{receive_errors},\"send_failures\":{send_failures},\"concealed\":{concealed},\"playout_delay_ms\":{playout_delay_ms}}}",
            self.millis(now)
        )
    }

    fn attempt_event(&mut self, name: &str, t: u128, attempt: u64) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"{name}\",\"t\":{t},\"attempt\":{attempt}}}"
        )
    }

    pub(crate) fn diagnostics(&mut self, diagnostics: &[Stamped]) -> io::Result<()> {
        for Stamped { at, diagnostic } in diagnostics {
            let t = self.millis(*at);
            match diagnostic {
                Diagnostic::Addresses(addresses) => writeln!(
                    self.out,
                    "{{\"event\":\"addresses\",\"t\":{t},\"addresses\":{}}}",
                    json_strings(addresses)
                ),
                Diagnostic::BindFailed {
                    address,
                    socket,
                    errno,
                } => writeln!(
                    self.out,
                    "{{\"event\":\"bind_failed\",\"t\":{t},\"address\":\"{address}\",\"socket\":\"{}\"{}}}",
                    socket_name(*socket),
                    errno_field(*errno)
                ),
                Diagnostic::LinkEndpoints(endpoints) => writeln!(
                    self.out,
                    "{{\"event\":\"link_endpoints\",\"t\":{t},\"endpoints\":{}}}",
                    json_strings(endpoints)
                ),
                Diagnostic::JoinStarted(endpoints) => writeln!(
                    self.out,
                    "{{\"event\":\"join_started\",\"t\":{t},\"endpoints\":{}}}",
                    json_strings(endpoints)
                ),
                Diagnostic::JoinEndpoint { endpoint, outcome } => writeln!(
                    self.out,
                    "{{\"event\":\"join_endpoint\",\"t\":{t},\"endpoint\":\"{endpoint}\",\"outcome\":\"{}\"{}}}",
                    outcome_name(*outcome),
                    errno_field(match outcome {
                        EndpointOutcome::ConnectFailed(errno) => *errno,
                        _ => None,
                    })
                ),
                Diagnostic::BootstrapResult(result) => writeln!(
                    self.out,
                    "{{\"event\":\"bootstrap_result\",\"t\":{t},{}}}",
                    result_fields(*result)
                ),
                Diagnostic::LocalCandidates { attempt, addresses } => writeln!(
                    self.out,
                    "{{\"event\":\"local_candidates\",\"t\":{t},\"attempt\":{attempt},\"addresses\":{}}}",
                    json_strings(addresses)
                ),
                Diagnostic::RemoteCandidates { attempt, addresses } => writeln!(
                    self.out,
                    "{{\"event\":\"remote_candidates\",\"t\":{t},\"attempt\":{attempt},\"addresses\":{}}}",
                    json_strings(addresses)
                ),
                Diagnostic::IceState { attempt, state } => writeln!(
                    self.out,
                    "{{\"event\":\"ice_state\",\"t\":{t},\"attempt\":{attempt},\"state\":\"{}\"}}",
                    ice_state_name(*state)
                ),
                Diagnostic::DtlsConnected { attempt } => writeln!(
                    self.out,
                    "{{\"event\":\"dtls_connected\",\"t\":{t},\"attempt\":{attempt}}}"
                ),
                Diagnostic::SecureReady {
                    attempt,
                    local_seat,
                    peer_seat,
                    peer,
                } => writeln!(
                    self.out,
                    "{{\"event\":\"secure_ready\",\"t\":{t},\"attempt\":{attempt},\"local_seat\":{local_seat},\"peer_seat\":{peer_seat},\"peer\":\"{peer}\"}}"
                ),
                Diagnostic::ReceiveError {
                    attempt,
                    local,
                    errno,
                    ignored,
                } => writeln!(
                    self.out,
                    "{{\"event\":\"receive_error\",\"t\":{t}{},\"local\":\"{local}\"{},\"ignored\":{ignored}}}",
                    attempt
                        .map(|attempt| format!(",\"attempt\":{attempt}"))
                        .unwrap_or_default(),
                    errno_field(*errno)
                ),
                Diagnostic::SendFailure {
                    attempt,
                    local,
                    remote,
                    errno,
                } => writeln!(
                    self.out,
                    "{{\"event\":\"send_failure\",\"t\":{t},\"attempt\":{attempt},\"local\":\"{local}\",\"remote\":\"{remote}\"{}}}",
                    errno_field(*errno)
                ),
                Diagnostic::PublicAddress {
                    address,
                    differs_by_server,
                } => writeln!(
                    self.out,
                    "{{\"event\":\"public_address\",\"t\":{t}{},\"differs_by_server\":{differs_by_server}}}",
                    address
                        .map(|address| format!(",\"address\":\"{address}\""))
                        .unwrap_or_default()
                ),
                Diagnostic::PublicAddressChanged(address) => writeln!(
                    self.out,
                    "{{\"event\":\"public_address_changed\",\"t\":{t},\"address\":\"{address}\"}}"
                ),
                Diagnostic::ReplyCreated => {
                    writeln!(self.out, "{{\"event\":\"reply_created\",\"t\":{t}}}")
                }
                Diagnostic::ReplyRefused(reason) => writeln!(
                    self.out,
                    "{{\"event\":\"reply_refused\",\"t\":{t},\"reason\":\"{}\"}}",
                    refusal_name(*reason)
                ),
                Diagnostic::ReplyAccepted { attempt } => {
                    self.attempt_event("reply_accepted", t, *attempt)
                }
                Diagnostic::ReplyFailed { attempt } => {
                    self.attempt_event("reply_failed", t, *attempt)
                }
                Diagnostic::ReplyContact { attempt } => {
                    self.attempt_event("reply_contact", t, *attempt)
                }
                Diagnostic::Interrupted { attempt } => {
                    self.attempt_event("interrupted", t, *attempt)
                }
                Diagnostic::Resumed { attempt } => self.attempt_event("resumed", t, *attempt),
                Diagnostic::AttemptFailed { attempt, error } => writeln!(
                    self.out,
                    "{{\"event\":\"attempt_failed\",\"t\":{t},\"attempt\":{attempt},{}}}",
                    error_fields(*error)
                ),
                Diagnostic::WorkerExit(exit) => writeln!(
                    self.out,
                    "{{\"event\":\"worker_exit\",\"t\":{t},{}}}",
                    exit_fields(*exit)
                ),
                Diagnostic::LogDropped(count) => writeln!(
                    self.out,
                    "{{\"event\":\"log_dropped\",\"t\":{t},\"count\":{count}}}"
                ),
            }?;
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }

    #[cfg(test)]
    pub(crate) fn into_inner(self) -> W {
        self.out
    }

    fn millis(&self, now: Instant) -> u128 {
        now.duration_since(self.start).as_millis()
    }
}

fn json_strings<T: Display>(items: &[T]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("\"{item}\"")).collect();
    format!("[{}]", quoted.join(","))
}

fn errno_field(errno: Option<i32>) -> String {
    errno
        .map(|errno| format!(",\"errno\":{errno}"))
        .unwrap_or_default()
}

fn socket_name(socket: SocketKind) -> &'static str {
    match socket {
        SocketKind::Udp => "udp",
        SocketKind::Tcp => "tcp",
    }
}

fn outcome_name(outcome: EndpointOutcome) -> &'static str {
    match outcome {
        EndpointOutcome::Refused => "refused",
        EndpointOutcome::TimedOut => "timed_out",
        EndpointOutcome::ConnectFailed(_) => "connect_failed",
        EndpointOutcome::Busy => "busy",
        EndpointOutcome::Full => "full",
        EndpointOutcome::Failed(error) | EndpointOutcome::FailedAfterReady(error) => match error {
            BootstrapError::Malformed => "failed_malformed",
            BootstrapError::Authentication => "failed_authentication",
            BootstrapError::Protocol => "failed_protocol",
            BootstrapError::Timeout => "failed_timeout",
            BootstrapError::Connect => "failed_connect",
            BootstrapError::Io => "failed_io",
            BootstrapError::Random => "failed_random",
            BootstrapError::ReservationExpired => "failed_reservation_expired",
        },
    }
}

fn result_fields(result: BootstrapResult) -> String {
    match result {
        BootstrapResult::Answer(endpoint) => {
            format!("\"result\":\"answer\",\"endpoint\":\"{endpoint}\"")
        }
        BootstrapResult::Rejected(endpoint, reason) => format!(
            "\"result\":\"rejected\",\"endpoint\":\"{endpoint}\",\"reason\":\"{}\"",
            reason_name(reason)
        ),
        BootstrapResult::Busy => "\"result\":\"busy\"".to_owned(),
        BootstrapResult::Full => "\"result\":\"full\"".to_owned(),
        BootstrapResult::Unreachable => "\"result\":\"unreachable\"".to_owned(),
        BootstrapResult::TimedOut => "\"result\":\"timed_out\"".to_owned(),
        BootstrapResult::Failed => "\"result\":\"failed\"".to_owned(),
    }
}

fn ice_state_name(state: IceState) -> &'static str {
    match state {
        IceState::New => "new",
        IceState::Checking => "checking",
        IceState::Connected => "connected",
        IceState::Completed => "completed",
        IceState::Disconnected => "disconnected",
    }
}

fn error_fields(error: WorkerError) -> String {
    format!(
        "\"category\":\"{}\"{}",
        category_name(error.category),
        errno_field(error.errno)
    )
}

fn exit_fields(exit: WorkerExit) -> String {
    match exit {
        WorkerExit::Shutdown => "\"reason\":\"shutdown\"".to_owned(),
        WorkerExit::Error(error) => format!("\"reason\":\"error\",{}", error_fields(error)),
        WorkerExit::Panic => "\"reason\":\"panic\"".to_owned(),
    }
}

fn category_name(category: WorkerErrorCategory) -> &'static str {
    match category {
        WorkerErrorCategory::Configuration => "configuration",
        WorkerErrorCategory::Signalling => "signalling",
        WorkerErrorCategory::Routing => "routing",
        WorkerErrorCategory::Protocol => "protocol",
        WorkerErrorCategory::Engine => "engine",
        WorkerErrorCategory::Io => "io",
        WorkerErrorCategory::Panic => "panic",
        WorkerErrorCategory::Timeout => "timeout",
    }
}

fn refusal_name(reason: ReplyError) -> &'static str {
    match reason {
        ReplyError::Invalid => "invalid",
        ReplyError::Busy => "busy",
        ReplyError::Full => "full",
        ReplyError::NotListening => "not_listening",
        ReplyError::Setup => "setup",
    }
}

fn reason_name(reason: RejectReason) -> &'static str {
    match reason {
        RejectReason::MalformedSdp => "malformed_sdp",
        RejectReason::UnsupportedSdp => "unsupported_sdp",
        RejectReason::LocalSetup => "local_setup",
    }
}

fn status_name(status: DirectStatus) -> &'static str {
    match status {
        DirectStatus::Idle { .. } => "idle",
        DirectStatus::PreparingLink { .. } => "preparing_link",
        DirectStatus::Listening { .. } => "listening",
        DirectStatus::LinkStale { .. } => "link_stale",
        DirectStatus::AwaitingPaste { .. } => "awaiting_paste",
        DirectStatus::CallEnded { .. } => "call_ended",
        DirectStatus::Connecting { .. } => "connecting",
        DirectStatus::SecurelyConnected { .. } => "securely_connected",
        DirectStatus::Relistening { .. } => "relistening",
        DirectStatus::Redialling { .. } => "redialling",
        DirectStatus::Unreachable { .. } => "unreachable",
        DirectStatus::Rejected { .. } => "rejected",
        DirectStatus::TimedOut { .. } => "timed_out",
        DirectStatus::RoomFull { .. } => "room_full",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::io::Write;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    use crate::net::direct::DirectSeat;

    const SECURE: DirectStatus = DirectStatus::SecurelyConnected {
        desired_muted: false,
        peer_muted: true,
        interrupted: false,
        local_seat: DirectSeat::One,
        peer_seat: DirectSeat::Zero,
        peer_address: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7000)),
    };

    #[derive(Default)]
    struct RecordingWriter {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl io::Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    // A strict test-only parser for the writer's flat objects: string keys, and
    // values that are strings, unsigned integers, booleans, or arrays of strings.
    fn parse_json_object(text: &str) -> Vec<(String, String)> {
        fn parse_string(rest: &str) -> (String, &str) {
            let rest = rest.strip_prefix('"').expect("expected opening quote");
            let end = rest.find('"').expect("unterminated string");
            assert!(!rest[..end].contains('\\'), "schema needs no escapes");
            (rest[..end].to_string(), &rest[end + 1..])
        }

        let mut rest = text.strip_prefix('{').expect("expected {");
        let mut pairs = Vec::new();
        loop {
            let (key, after_key) = parse_string(rest);
            rest = after_key.strip_prefix(':').expect("expected :");
            let value_len = if rest.starts_with('[') {
                rest.find(']').expect("unterminated array") + 1
            } else {
                rest.find([',', '}'])
                    .expect("unterminated value before , or }")
            };
            let value = &rest[..value_len];
            assert!(
                is_string_array(value)
                    || value == "true"
                    || value == "false"
                    || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
                    || (value.starts_with('"') && value.ends_with('"') && value.len() >= 2),
                "invalid value {value:?}"
            );
            pairs.push((key, value.to_string()));
            let (sep, after) = rest[value_len..].split_at(1);
            rest = after;
            match sep {
                "," => {}
                "}" => break,
                _ => unreachable!(),
            }
        }
        assert!(rest.is_empty(), "trailing bytes after object: {rest:?}");
        pairs
    }

    fn is_string_array(value: &str) -> bool {
        let Some(items) = value
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
        else {
            return false;
        };
        items.is_empty()
            || items.split(',').all(|item| {
                item.len() >= 2
                    && item.starts_with('"')
                    && item.ends_with('"')
                    && !item[1..item.len() - 1].contains(['"', '\\'])
            })
    }

    fn assert_json_line(line: &[u8]) {
        assert!(line.ends_with(b"\n"), "line not newline-terminated");
        let text = std::str::from_utf8(&line[..line.len() - 1]).unwrap();
        let pairs = parse_json_object(text);
        assert_eq!(pairs[0].0, "event", "first key must be event");
        assert!(
            pairs.iter().any(|(key, value)| key == "t"
                && !value.is_empty()
                && value.bytes().all(|b| b.is_ascii_digit())),
            "missing integer t"
        );
    }

    #[test]
    fn direct_link_lines_are_byte_exact_and_ordered() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer
                .link_minted(start + Duration::from_millis(7))
                .unwrap();
            writer
                .seat_assigned(start + Duration::from_millis(11), 0)
                .unwrap();
            writer
                .peer_connected(start + Duration::from_millis(11))
                .unwrap();
        }
        assert_eq!(
            buf,
            b"{\"event\":\"link_minted\",\"t\":7}\n\
              {\"event\":\"seat_assigned\",\"t\":11,\"seat\":0}\n\
              {\"event\":\"peer_connected\",\"t\":11}\n"
        );
    }

    #[test]
    fn peer_connected_line_is_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer.peer_connected(start).unwrap();
        }
        assert_eq!(buf, b"{\"event\":\"peer_connected\",\"t\":0}\n");
    }

    #[test]
    fn peer_lost_line_is_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer.peer_lost(start).unwrap();
        }
        assert_eq!(buf, b"{\"event\":\"peer_lost\",\"t\":0}\n");
    }

    #[test]
    fn peer_muted_line_is_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer.peer_muted(start, true).unwrap();
            writer.peer_muted(start, false).unwrap();
        }
        assert_eq!(
            buf,
            b"{\"event\":\"peer_muted\",\"t\":0,\"muted\":true}\n\
              {\"event\":\"peer_muted\",\"t\":0,\"muted\":false}\n"
        );
    }

    #[test]
    fn stats_line_is_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            let counters = DirectCounters {
                underruns: 1,
                outbound_overflows: 2,
                playout_overflows: 3,
                receive_errors: 4,
                send_failures: 5,
                concealed: 6,
                playout_delay_ms: 7,
            };
            writer.stats(start, counters).unwrap();
        }
        assert_eq!(
            buf,
            b"{\"event\":\"stats\",\"t\":0,\"underruns\":1,\"outbound_overflows\":2,\
              \"playout_overflows\":3,\"receive_errors\":4,\"send_failures\":5,\"concealed\":6,\"playout_delay_ms\":7}\n"
        );
    }

    #[test]
    fn session_start_line_is_byte_exact_with_and_without_commit() {
        let start = Instant::now();
        let wall_clock = UNIX_EPOCH + Duration::from_millis(1_759_000_000_123);
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer
                .session_start(
                    start + Duration::from_millis(3),
                    wall_clock,
                    SessionMode::Tui,
                    Some("8492241"),
                )
                .unwrap();
            writer
                .session_start(start, wall_clock, SessionMode::Headless, None)
                .unwrap();
        }
        let version = env!("CARGO_PKG_VERSION");
        let os = std::env::consts::OS;
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            format!(
                "{{\"event\":\"session_start\",\"t\":3,\"unix_ms\":1759000000123,\"version\":\"{version}\",\"commit\":\"8492241\",\"os\":\"{os}\",\"mode\":\"tui\"}}\n\
                 {{\"event\":\"session_start\",\"t\":0,\"unix_ms\":1759000000123,\"version\":\"{version}\",\"os\":\"{os}\",\"mode\":\"headless\"}}\n"
            )
        );
    }

    #[test]
    fn status_lines_are_byte_exact_snake_case_variant_names() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            for status in [
                DirectStatus::Idle {
                    desired_muted: true,
                },
                DirectStatus::Listening {
                    desired_muted: false,
                },
                DirectStatus::Connecting {
                    desired_muted: false,
                },
                SECURE,
                DirectStatus::Relistening {
                    desired_muted: false,
                },
                DirectStatus::Redialling {
                    desired_muted: false,
                },
                DirectStatus::Unreachable {
                    desired_muted: false,
                },
                DirectStatus::Rejected {
                    desired_muted: false,
                },
                DirectStatus::TimedOut {
                    desired_muted: false,
                },
                DirectStatus::RoomFull {
                    desired_muted: false,
                },
            ] {
                writer
                    .status(start + Duration::from_millis(5), status)
                    .unwrap();
            }
        }
        let expected: String = [
            "idle",
            "listening",
            "connecting",
            "securely_connected",
            "relistening",
            "redialling",
            "unreachable",
            "rejected",
            "timed_out",
            "room_full",
        ]
        .iter()
        .map(|name| format!("{{\"event\":\"status\",\"t\":5,\"status\":\"{name}\"}}\n"))
        .collect();
        assert_eq!(String::from_utf8(buf).unwrap(), expected);
    }

    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);

    fn loopback(port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
    }

    fn stamped(at: Instant, diagnostics: impl IntoIterator<Item = Diagnostic>) -> Vec<Stamped> {
        diagnostics
            .into_iter()
            .map(|diagnostic| Stamped { at, diagnostic })
            .collect()
    }

    fn peer(port: u16) -> SocketAddr {
        SocketAddr::V4(loopback(port))
    }

    fn every_diagnostic_family() -> Vec<Diagnostic> {
        vec![
            Diagnostic::LocalCandidates {
                attempt: 2,
                addresses: vec![peer(6000)],
            },
            Diagnostic::RemoteCandidates {
                attempt: 2,
                addresses: vec![peer(6001)],
            },
            Diagnostic::IceState {
                attempt: 2,
                state: IceState::Checking,
            },
            Diagnostic::DtlsConnected { attempt: 2 },
            Diagnostic::SecureReady {
                attempt: 2,
                local_seat: 1,
                peer_seat: 0,
                peer: peer(6001),
            },
            Diagnostic::ReceiveError {
                attempt: Some(2),
                local: peer(6000),
                errno: Some(65),
                ignored: true,
            },
            Diagnostic::AttemptFailed {
                attempt: 2,
                error: io_error(Some(5)),
            },
            Diagnostic::WorkerExit(WorkerExit::Error(io_error(Some(5)))),
            Diagnostic::LogDropped(3),
            Diagnostic::Addresses(vec![Ipv4Addr::LOCALHOST, LAN]),
            Diagnostic::BindFailed {
                address: LAN,
                socket: SocketKind::Udp,
                errno: Some(49),
            },
            Diagnostic::LinkEndpoints(vec![loopback(5000), SocketAddrV4::new(LAN, 5001)]),
            Diagnostic::JoinStarted(vec![loopback(5000)]),
            Diagnostic::JoinEndpoint {
                endpoint: loopback(5000),
                outcome: EndpointOutcome::ConnectFailed(Some(65)),
            },
            Diagnostic::BootstrapResult(BootstrapResult::Answer(loopback(5001))),
        ]
    }

    #[test]
    fn address_and_link_diagnostic_lines_are_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer
                .diagnostics(&stamped(
                    start + Duration::from_millis(4),
                    [
                        Diagnostic::Addresses(vec![Ipv4Addr::LOCALHOST, LAN]),
                        Diagnostic::BindFailed {
                            address: LAN,
                            socket: SocketKind::Udp,
                            errno: Some(49),
                        },
                        Diagnostic::BindFailed {
                            address: LAN,
                            socket: SocketKind::Tcp,
                            errno: None,
                        },
                        Diagnostic::LinkEndpoints(vec![
                            loopback(5000),
                            SocketAddrV4::new(LAN, 5001),
                        ]),
                        Diagnostic::JoinStarted(vec![loopback(5000)]),
                    ],
                ))
                .unwrap();
        }
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"event\":\"addresses\",\"t\":4,\"addresses\":[\"127.0.0.1\",\"192.168.1.20\"]}\n\
             {\"event\":\"bind_failed\",\"t\":4,\"address\":\"192.168.1.20\",\"socket\":\"udp\",\"errno\":49}\n\
             {\"event\":\"bind_failed\",\"t\":4,\"address\":\"192.168.1.20\",\"socket\":\"tcp\"}\n\
             {\"event\":\"link_endpoints\",\"t\":4,\"endpoints\":[\"127.0.0.1:5000\",\"192.168.1.20:5001\"]}\n\
             {\"event\":\"join_started\",\"t\":4,\"endpoints\":[\"127.0.0.1:5000\"]}\n"
        );
    }

    #[test]
    fn join_endpoint_lines_are_byte_exact_for_every_outcome() {
        let start = Instant::now();
        let outcomes = [
            (EndpointOutcome::Refused, "\"outcome\":\"refused\""),
            (EndpointOutcome::TimedOut, "\"outcome\":\"timed_out\""),
            (
                EndpointOutcome::ConnectFailed(Some(65)),
                "\"outcome\":\"connect_failed\",\"errno\":65",
            ),
            (
                EndpointOutcome::ConnectFailed(None),
                "\"outcome\":\"connect_failed\"",
            ),
            (EndpointOutcome::Busy, "\"outcome\":\"busy\""),
            (EndpointOutcome::Full, "\"outcome\":\"full\""),
            (
                EndpointOutcome::Failed(BootstrapError::Malformed),
                "\"outcome\":\"failed_malformed\"",
            ),
            (
                EndpointOutcome::Failed(BootstrapError::Authentication),
                "\"outcome\":\"failed_authentication\"",
            ),
            (
                EndpointOutcome::Failed(BootstrapError::Protocol),
                "\"outcome\":\"failed_protocol\"",
            ),
            (
                EndpointOutcome::Failed(BootstrapError::Timeout),
                "\"outcome\":\"failed_timeout\"",
            ),
            (
                EndpointOutcome::Failed(BootstrapError::Connect),
                "\"outcome\":\"failed_connect\"",
            ),
            (
                EndpointOutcome::Failed(BootstrapError::Io),
                "\"outcome\":\"failed_io\"",
            ),
            (
                EndpointOutcome::Failed(BootstrapError::Random),
                "\"outcome\":\"failed_random\"",
            ),
            (
                EndpointOutcome::Failed(BootstrapError::ReservationExpired),
                "\"outcome\":\"failed_reservation_expired\"",
            ),
        ];
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            let diagnostics = stamped(
                start + Duration::from_millis(6),
                outcomes
                    .iter()
                    .map(|&(outcome, _)| Diagnostic::JoinEndpoint {
                        endpoint: loopback(5000),
                        outcome,
                    }),
            );
            writer.diagnostics(&diagnostics).unwrap();
        }
        let expected: String = outcomes
            .iter()
            .map(|(_, fields)| {
                format!(
                    "{{\"event\":\"join_endpoint\",\"t\":6,\"endpoint\":\"127.0.0.1:5000\",{fields}}}\n"
                )
            })
            .collect();
        assert_eq!(String::from_utf8(buf).unwrap(), expected);
    }

    #[test]
    fn bootstrap_result_lines_are_byte_exact_for_every_result() {
        let start = Instant::now();
        let results = [
            (
                BootstrapResult::Answer(loopback(5001)),
                "\"result\":\"answer\",\"endpoint\":\"127.0.0.1:5001\"",
            ),
            (
                BootstrapResult::Rejected(loopback(5001), RejectReason::MalformedSdp),
                "\"result\":\"rejected\",\"endpoint\":\"127.0.0.1:5001\",\"reason\":\"malformed_sdp\"",
            ),
            (
                BootstrapResult::Rejected(loopback(5001), RejectReason::UnsupportedSdp),
                "\"result\":\"rejected\",\"endpoint\":\"127.0.0.1:5001\",\"reason\":\"unsupported_sdp\"",
            ),
            (
                BootstrapResult::Rejected(loopback(5001), RejectReason::LocalSetup),
                "\"result\":\"rejected\",\"endpoint\":\"127.0.0.1:5001\",\"reason\":\"local_setup\"",
            ),
            (BootstrapResult::Busy, "\"result\":\"busy\""),
            (BootstrapResult::Full, "\"result\":\"full\""),
            (BootstrapResult::Unreachable, "\"result\":\"unreachable\""),
            (BootstrapResult::TimedOut, "\"result\":\"timed_out\""),
            (BootstrapResult::Failed, "\"result\":\"failed\""),
        ];
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            let diagnostics = stamped(
                start + Duration::from_millis(8),
                results
                    .iter()
                    .map(|&(result, _)| Diagnostic::BootstrapResult(result)),
            );
            writer.diagnostics(&diagnostics).unwrap();
        }
        let expected: String = results
            .iter()
            .map(|(_, fields)| format!("{{\"event\":\"bootstrap_result\",\"t\":8,{fields}}}\n"))
            .collect();
        assert_eq!(String::from_utf8(buf).unwrap(), expected);
    }

    fn io_error(errno: Option<i32>) -> WorkerError {
        WorkerError {
            category: WorkerErrorCategory::Io,
            message: "direct datagram I/O failed",
            errno,
        }
    }

    #[test]
    fn ice_receive_failure_and_exit_lines_are_byte_exact() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let engine = WorkerError {
            category: WorkerErrorCategory::Engine,
            message: "direct secure engine failed",
            errno: None,
        };
        let diagnostics = [
            Diagnostic::LocalCandidates {
                attempt: 2,
                addresses: vec![peer(6000), SocketAddr::new(LAN.into(), 6002)],
            },
            Diagnostic::RemoteCandidates {
                attempt: 2,
                addresses: vec![peer(6001)],
            },
            Diagnostic::IceState {
                attempt: 2,
                state: IceState::New,
            },
            Diagnostic::IceState {
                attempt: 2,
                state: IceState::Checking,
            },
            Diagnostic::IceState {
                attempt: 2,
                state: IceState::Connected,
            },
            Diagnostic::IceState {
                attempt: 2,
                state: IceState::Completed,
            },
            Diagnostic::IceState {
                attempt: 2,
                state: IceState::Disconnected,
            },
            Diagnostic::DtlsConnected { attempt: 2 },
            Diagnostic::SecureReady {
                attempt: 2,
                local_seat: 1,
                peer_seat: 0,
                peer: peer(6001),
            },
            Diagnostic::ReceiveError {
                attempt: Some(2),
                local: peer(6000),
                errno: Some(65),
                ignored: true,
            },
            Diagnostic::ReceiveError {
                attempt: None,
                local: peer(6000),
                errno: None,
                ignored: false,
            },
            Diagnostic::AttemptFailed {
                attempt: 2,
                error: io_error(Some(5)),
            },
            Diagnostic::AttemptFailed {
                attempt: 3,
                error: engine,
            },
            Diagnostic::WorkerExit(WorkerExit::Shutdown),
            Diagnostic::WorkerExit(WorkerExit::Error(io_error(Some(5)))),
            Diagnostic::WorkerExit(WorkerExit::Error(engine)),
            Diagnostic::WorkerExit(WorkerExit::Panic),
            Diagnostic::LogDropped(17),
            Diagnostic::SendFailure {
                attempt: 2,
                local: peer(6000),
                remote: peer(6001),
                errno: Some(65),
            },
            Diagnostic::SendFailure {
                attempt: 2,
                local: peer(6000),
                remote: peer(6001),
                errno: None,
            },
            Diagnostic::PublicAddress {
                address: Some(SocketAddrV4::new(LAN, 6100)),
                differs_by_server: true,
            },
            Diagnostic::PublicAddress {
                address: None,
                differs_by_server: false,
            },
            Diagnostic::PublicAddressChanged(SocketAddrV4::new(LAN, 6101)),
            Diagnostic::ReplyCreated,
            Diagnostic::ReplyAccepted { attempt: 3 },
            Diagnostic::ReplyRefused(ReplyError::Busy),
            Diagnostic::ReplyFailed { attempt: 3 },
            Diagnostic::ReplyContact { attempt: 3 },
            Diagnostic::Interrupted { attempt: 3 },
            Diagnostic::Resumed { attempt: 3 },
        ];
        let diagnostics: Vec<Stamped> = diagnostics
            .into_iter()
            .zip(0..)
            .map(|(diagnostic, millis)| Stamped {
                at: at(millis),
                diagnostic,
            })
            .collect();
        let mut buf = Vec::new();
        EventWriter::new(start, &mut buf)
            .diagnostics(&diagnostics)
            .unwrap();

        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"event\":\"local_candidates\",\"t\":0,\"attempt\":2,\"addresses\":[\"127.0.0.1:6000\",\"192.168.1.20:6002\"]}\n\
             {\"event\":\"remote_candidates\",\"t\":1,\"attempt\":2,\"addresses\":[\"127.0.0.1:6001\"]}\n\
             {\"event\":\"ice_state\",\"t\":2,\"attempt\":2,\"state\":\"new\"}\n\
             {\"event\":\"ice_state\",\"t\":3,\"attempt\":2,\"state\":\"checking\"}\n\
             {\"event\":\"ice_state\",\"t\":4,\"attempt\":2,\"state\":\"connected\"}\n\
             {\"event\":\"ice_state\",\"t\":5,\"attempt\":2,\"state\":\"completed\"}\n\
             {\"event\":\"ice_state\",\"t\":6,\"attempt\":2,\"state\":\"disconnected\"}\n\
             {\"event\":\"dtls_connected\",\"t\":7,\"attempt\":2}\n\
             {\"event\":\"secure_ready\",\"t\":8,\"attempt\":2,\"local_seat\":1,\"peer_seat\":0,\"peer\":\"127.0.0.1:6001\"}\n\
             {\"event\":\"receive_error\",\"t\":9,\"attempt\":2,\"local\":\"127.0.0.1:6000\",\"errno\":65,\"ignored\":true}\n\
             {\"event\":\"receive_error\",\"t\":10,\"local\":\"127.0.0.1:6000\",\"ignored\":false}\n\
             {\"event\":\"attempt_failed\",\"t\":11,\"attempt\":2,\"category\":\"io\",\"errno\":5}\n\
             {\"event\":\"attempt_failed\",\"t\":12,\"attempt\":3,\"category\":\"engine\"}\n\
             {\"event\":\"worker_exit\",\"t\":13,\"reason\":\"shutdown\"}\n\
             {\"event\":\"worker_exit\",\"t\":14,\"reason\":\"error\",\"category\":\"io\",\"errno\":5}\n\
             {\"event\":\"worker_exit\",\"t\":15,\"reason\":\"error\",\"category\":\"engine\"}\n\
             {\"event\":\"worker_exit\",\"t\":16,\"reason\":\"panic\"}\n\
             {\"event\":\"log_dropped\",\"t\":17,\"count\":17}\n\
             {\"event\":\"send_failure\",\"t\":18,\"attempt\":2,\"local\":\"127.0.0.1:6000\",\"remote\":\"127.0.0.1:6001\",\"errno\":65}\n\
             {\"event\":\"send_failure\",\"t\":19,\"attempt\":2,\"local\":\"127.0.0.1:6000\",\"remote\":\"127.0.0.1:6001\"}\n\
             {\"event\":\"public_address\",\"t\":20,\"address\":\"192.168.1.20:6100\",\"differs_by_server\":true}\n\
             {\"event\":\"public_address\",\"t\":21,\"differs_by_server\":false}\n\
             {\"event\":\"public_address_changed\",\"t\":22,\"address\":\"192.168.1.20:6101\"}\n\
             {\"event\":\"reply_created\",\"t\":23}\n\
             {\"event\":\"reply_accepted\",\"t\":24,\"attempt\":3}\n\
             {\"event\":\"reply_refused\",\"t\":25,\"reason\":\"busy\"}\n\
             {\"event\":\"reply_failed\",\"t\":26,\"attempt\":3}\n\
             {\"event\":\"reply_contact\",\"t\":27,\"attempt\":3}\n\
             {\"event\":\"interrupted\",\"t\":28,\"attempt\":3}\n\
             {\"event\":\"resumed\",\"t\":29,\"attempt\":3}\n"
        );
    }

    #[test]
    fn worker_error_categories_are_snake_case() {
        let start = Instant::now();
        let categories = [
            (WorkerErrorCategory::Configuration, "configuration"),
            (WorkerErrorCategory::Signalling, "signalling"),
            (WorkerErrorCategory::Routing, "routing"),
            (WorkerErrorCategory::Protocol, "protocol"),
            (WorkerErrorCategory::Engine, "engine"),
            (WorkerErrorCategory::Io, "io"),
            (WorkerErrorCategory::Panic, "panic"),
            (WorkerErrorCategory::Timeout, "timeout"),
        ];
        let mut buf = Vec::new();
        let diagnostics = stamped(
            start,
            categories
                .iter()
                .map(|&(category, _)| Diagnostic::AttemptFailed {
                    attempt: 0,
                    error: WorkerError {
                        category,
                        message: "",
                        errno: None,
                    },
                }),
        );
        EventWriter::new(start, &mut buf)
            .diagnostics(&diagnostics)
            .unwrap();

        let expected: String = categories
            .iter()
            .map(|(_, name)| {
                format!(
                    "{{\"event\":\"attempt_failed\",\"t\":0,\"attempt\":0,\"category\":\"{name}\"}}\n"
                )
            })
            .collect();
        assert_eq!(String::from_utf8(buf).unwrap(), expected);
    }

    #[test]
    fn timestamp_is_elapsed_millis_from_injected_instant() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer
                .peer_connected(start + Duration::from_millis(1234))
                .unwrap();
        }
        assert_eq!(buf, b"{\"event\":\"peer_connected\",\"t\":1234}\n");
    }

    #[test]
    fn every_line_is_a_parseable_json_object() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer
                .session_start(start, SystemTime::now(), SessionMode::Tui, Some("8492241"))
                .unwrap();
            writer
                .session_start(start, SystemTime::now(), SessionMode::Headless, GIT_COMMIT)
                .unwrap();
            writer.status(start, SECURE).unwrap();
            writer.link_minted(start).unwrap();
            writer.seat_assigned(start, 1).unwrap();
            writer.peer_connected(start).unwrap();
            writer.peer_lost(start).unwrap();
            writer.peer_muted(start, true).unwrap();
            writer.stats(start, DirectCounters::default()).unwrap();
            writer
                .diagnostics(&stamped(start, every_diagnostic_family()))
                .unwrap();
        }
        let lines: Vec<&[u8]> = buf.split_inclusive(|&b| b == b'\n').collect();
        assert_eq!(lines.len(), 9 + every_diagnostic_family().len());
        for line in lines {
            assert_json_line(line);
        }
    }

    #[test]
    fn writing_does_not_flush_but_flush_writes_through() {
        let start = Instant::now();
        let mut rec = RecordingWriter::default();
        {
            let mut writer = EventWriter::new(start, &mut rec);
            writer.peer_connected(start).unwrap();
        }
        assert_eq!(rec.flushes, 0);

        let mut rec = RecordingWriter::default();
        {
            let mut writer = EventWriter::new(start, &mut rec);
            writer.peer_connected(start).unwrap();
            writer.flush().unwrap();
            writer.flush().unwrap();
        }
        assert_eq!(rec.flushes, 2);
    }

    #[test]
    fn default_log_is_named_by_unix_seconds_and_pid_and_owner_only() {
        let dir = TempDir::new("default");
        let before = unix_seconds();
        let mut out = create_default_log(dir.path()).unwrap();
        let after = unix_seconds();
        out.write_all(b"line\n").unwrap();
        out.flush().unwrap();

        let entries: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        let name = entries[0].file_name().unwrap().to_str().unwrap();
        let (seconds, pid) = name
            .strip_prefix("resonance-")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .and_then(|rest| rest.split_once('-'))
            .unwrap_or_else(|| panic!("unexpected log name {name}"));
        assert!((before..=after).contains(&seconds.parse().unwrap()));
        assert_eq!(pid, std::process::id().to_string());
        assert_eq!(mode(&entries[0]), 0o600);
        assert_eq!(fs::read(&entries[0]).unwrap(), b"line\n");
    }

    #[test]
    fn explicit_log_is_created_owner_only_and_truncates_at_its_path() {
        let dir = TempDir::new("explicit");
        let fresh = dir.path().join("fresh.jsonl");
        create_log(&fresh).unwrap().flush().unwrap();
        assert_eq!(mode(&fresh), 0o600);

        let existing = dir.path().join("existing.jsonl");
        fs::write(&existing, b"stale contents\n").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o644)).unwrap();
        let mut out = create_log(&existing).unwrap();
        out.write_all(b"new\n").unwrap();
        out.flush().unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"new\n");
        assert_eq!(mode(&existing), 0o600);

        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["existing.jsonl", "fresh.jsonl"]);
    }

    #[test]
    fn best_effort_log_warns_once_then_drops_writes_while_explicit_log_errors() {
        let warnings = Rc::new(Cell::new(0));
        let counted = warnings.clone();
        let start = Instant::now();
        let mut writer = EventWriter::new(
            start,
            BestEffort::new(FailAfter::new(1), move |_: &io::Error| {
                counted.set(counted.get() + 1)
            }),
        );

        writer.peer_connected(start).unwrap();
        writer.peer_lost(start).unwrap();
        writer.flush().unwrap();
        writer.stats(start, DirectCounters::default()).unwrap();
        writer.flush().unwrap();

        assert_eq!(warnings.get(), 1);
        let inner = writer.into_inner();
        assert!(inner.out.is_none());

        let mut explicit = EventWriter::new(start, FailAfter::new(0));
        assert!(explicit.peer_connected(start).is_err());
        let mut explicit = EventWriter::new(start, FailingFlush);
        explicit.peer_connected(start).unwrap();
        assert!(explicit.flush().is_err());
    }

    #[test]
    fn best_effort_flush_failure_warns_once_and_disables() {
        let warnings = Rc::new(Cell::new(0));
        let counted = warnings.clone();
        let mut log = BestEffort::new(FailingFlush, move |_: &io::Error| {
            counted.set(counted.get() + 1)
        });

        log.write_all(b"line\n").unwrap();
        log.flush().unwrap();
        log.write_all(b"line\n").unwrap();
        log.flush().unwrap();

        assert_eq!(warnings.get(), 1);
        assert!(log.out.is_none());
    }

    #[test]
    fn default_log_creation_failure_warns_once_and_continues_without_a_file() {
        let dir = TempDir::new("missing");
        let missing = dir.path().join("missing");
        let warnings = Rc::new(Cell::new(0));
        let counted = warnings.clone();

        let mut writer = EventWriter::new(
            Instant::now(),
            open_best_effort(&missing, move |_: &io::Error| {
                counted.set(counted.get() + 1)
            }),
        );
        writer.peer_connected(Instant::now()).unwrap();
        writer.flush().unwrap();

        assert_eq!(warnings.get(), 1);
        assert!(!missing.exists());
    }

    #[test]
    fn default_log_open_writes_through_to_the_created_file() {
        let dir = TempDir::new("open");
        let mut log = open_best_effort(dir.path(), |error: &io::Error| {
            panic!("unexpected warning: {error}")
        });
        log.write_all(b"line\n").unwrap();
        log.flush().unwrap();

        let entries: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(fs::read(&entries[0]).unwrap(), b"line\n");
    }

    struct FailAfter {
        remaining: usize,
    }

    impl FailAfter {
        fn new(successful_writes: usize) -> Self {
            Self {
                remaining: successful_writes,
            }
        }
    }

    impl io::Write for FailAfter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::other("injected write failure"));
            }
            self.remaining -= 1;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailingFlush;

    impl io::Write for FailingFlush {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("injected flush failure"))
        }
    }

    fn unix_seconds() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "resonance-events-{}-{name}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
