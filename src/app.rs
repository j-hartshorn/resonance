use std::fmt;
use std::future::Future;
use std::io::{self, Write};
use std::mem::discriminant;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::ExecutableCommand;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
    KeyEventKind,
};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use tokio::time::{MissedTickBehavior, interval};

use crate::audio::aec::Session;
use crate::audio::batch::{MetaConsumer, Pairing};
use crate::audio::capture::{Capture, RingConsumer};
use crate::audio::playback::{Playback, PlaybackHandle, PlaybackState, RenderMode};
use crate::clipboard::{Clipboard, CopyFailure, CopyState};
use crate::dsp::amplitude::AmplitudeMeter;
use crate::dsp::spectrum::SpectrumAnalyser;
use crate::dsp::{VisualMode, Visualiser};
use crate::headless::events::EventWriter;
use crate::net::direct::{
    Diagnosed, DirectCounters, DirectSession, DirectStatus, MintError, Notice, PendingReply,
    ReplyError, ReplyReason, SessionJoinError, Stamped, WorkerError, WorkerEvent,
};
use crate::seat::relative_azimuth;
use crate::tuning::FPS;
use crate::ui;

const FRAME: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);
const DRAIN_BUF: usize = 1024;
const JOIN_INPUT_MAX_BYTES: usize = 512;
const SESSION_LOG_FAILED: &str = "Could not write the session log. Logging stopped.";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum View {
    #[default]
    Controls,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Continue,
    Quit,
}

#[derive(PartialEq, Eq)]
enum AppAction {
    Copy(String),
    CancelClipboard,
    Join(String),
}

impl fmt::Debug for AppAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Copy(_) => "Copy(<redacted capability>)",
            Self::CancelClipboard => "CancelClipboard",
            Self::Join(_) => "Join(<redacted capability>)",
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct KeyResult {
    outcome: Outcome,
    action: Option<AppAction>,
}

impl KeyResult {
    fn continue_without_action() -> Self {
        Self {
            outcome: Outcome::Continue,
            action: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodeEditorError {
    TooLong,
    Invalid,
    Connected,
    ClipboardCleanup,
    Reply(ReplyError),
}

impl CodeEditorError {
    fn message(self) -> &'static str {
        match self {
            Self::TooLong => "Link is too long (maximum 512 bytes).",
            Self::Invalid => "Enter a valid direct link.",
            Self::Connected => "Joining unavailable: calls support 2 people.",
            Self::ClipboardCleanup => "Could not confirm clipboard cleanup.",
            Self::Reply(ReplyError::Invalid) => "That code is not for this link.",
            Self::Reply(ReplyError::Busy) => "Someone else is joining. Try again shortly.",
            Self::Reply(ReplyError::Full) => "The call is already full.",
            Self::Reply(ReplyError::NotListening) => "No link is waiting for a reply.",
            Self::Reply(ReplyError::Setup) => "Could not use that code.",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EditorPurpose {
    #[default]
    Join,
    Reply,
}

#[derive(Default)]
struct CodeEditor {
    purpose: EditorPurpose,
    input: String,
    cursor: usize,
    error: Option<CodeEditorError>,
}

impl CodeEditor {
    fn insert(&mut self, value: &str) {
        if self.input.len() + value.len() > JOIN_INPUT_MAX_BYTES {
            self.error = Some(CodeEditorError::TooLong);
            return;
        }
        self.input.insert_str(self.cursor, value);
        self.cursor += value.len();
        self.error = None;
    }

    fn move_left(&mut self) {
        if let Some((cursor, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.cursor = cursor;
        }
    }

    fn move_right(&mut self) {
        if let Some(character) = self.input[self.cursor..].chars().next() {
            self.cursor += character.len_utf8();
        }
    }

    fn backspace(&mut self) {
        let Some((start, _)) = self.input[..self.cursor].char_indices().next_back() else {
            return;
        };
        self.input.drain(start..self.cursor);
        self.cursor = start;
        self.error = None;
    }

    fn delete(&mut self) {
        let Some(character) = self.input[self.cursor..].chars().next() else {
            return;
        };
        self.input
            .drain(self.cursor..self.cursor + character.len_utf8());
        self.error = None;
    }
}

enum LinkModal {
    PreparingLink,
    ReadOnly(String),
    Reply(PendingReply),
    CodeEditor(CodeEditor),
}

struct Output {
    visualiser: Box<dyn Visualiser>,
    sample_rate: u32,
    levels: Vec<f32>,
    state: PlaybackState,
    frozen: bool,
    latency: Option<Duration>,
}

struct Aec {
    session: Session,
    fed_by_playback: bool,
}

trait DirectPort {
    fn mint(&mut self) -> Result<Option<String>, MintError>;
    fn link(&self) -> Option<String>;
    fn accept_reply(&mut self, code: &str) -> Result<(), ReplyError>;
    fn pending_reply(&self) -> Option<PendingReply>;
    fn cancel_join(&mut self);
    fn take_notice(&mut self) -> Option<Notice>;
    fn validate_join(&self, uri: &str) -> Result<(), SessionJoinError>;
    fn join(&mut self, uri: &str) -> Result<(), SessionJoinError>;
    fn status(&mut self) -> DirectStatus;
    fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError>;
    fn set_muted(&mut self, muted: bool) -> Result<(), WorkerError>;
    fn counters(&self) -> DirectCounters;
    fn drain_events(&mut self) -> Vec<WorkerEvent>;
    fn drain_diagnostics(&mut self) -> Vec<Stamped>;
    fn shutdown(self: Box<Self>) -> Diagnosed<Result<(), WorkerError>>;
}

impl DirectPort for DirectSession {
    fn mint(&mut self) -> Result<Option<String>, MintError> {
        DirectSession::mint(self)
    }

    fn link(&self) -> Option<String> {
        DirectSession::link(self).map(str::to_owned)
    }

    fn accept_reply(&mut self, code: &str) -> Result<(), ReplyError> {
        DirectSession::accept_reply(self, code)
    }

    fn pending_reply(&self) -> Option<PendingReply> {
        DirectSession::pending_reply(self).cloned()
    }

    fn cancel_join(&mut self) {
        DirectSession::cancel_join(self);
    }

    fn take_notice(&mut self) -> Option<Notice> {
        DirectSession::take_notice(self)
    }

    fn validate_join(&self, uri: &str) -> Result<(), SessionJoinError> {
        DirectSession::validate_join(self, uri)
    }

    fn join(&mut self, uri: &str) -> Result<(), SessionJoinError> {
        DirectSession::join(self, uri)
    }

    fn status(&mut self) -> DirectStatus {
        DirectSession::status(self)
    }

    fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError> {
        DirectSession::push_samples(self, samples)
    }

    fn set_muted(&mut self, muted: bool) -> Result<(), WorkerError> {
        DirectSession::set_muted(self, muted)
    }

    fn counters(&self) -> DirectCounters {
        DirectSession::counters(self)
    }

    fn drain_events(&mut self) -> Vec<WorkerEvent> {
        DirectSession::drain_events(self)
    }

    fn drain_diagnostics(&mut self) -> Vec<Stamped> {
        DirectSession::drain_diagnostics(self)
    }

    fn shutdown(self: Box<Self>) -> Diagnosed<Result<(), WorkerError>> {
        (*self).shutdown()
    }
}

struct Direct {
    port: Box<dyn DirectPort>,
    status: DirectStatus,
    message: Option<&'static str>,
    log_failed: bool,
}

struct SessionLog {
    events: EventWriter<Box<dyn Write>>,
    start: Instant,
    status: Option<DirectStatus>,
    link: Option<String>,
    connected_attempt: Option<u64>,
    peer_muted: bool,
    stats_emitted: u64,
}

impl SessionLog {
    fn new(start: Instant, events: EventWriter<Box<dyn Write>>) -> Self {
        Self {
            events,
            start,
            status: None,
            link: None,
            connected_attempt: None,
            peer_muted: false,
            stats_emitted: 0,
        }
    }

    fn link_minted(&mut self, now: Instant, link: &str) -> io::Result<()> {
        if self.link.as_deref() == Some(link) {
            return Ok(());
        }
        self.link = Some(link.to_owned());
        self.events.link_minted(now)?;
        self.events.flush()
    }

    fn diagnostics(&mut self, diagnostics: &[Stamped]) -> io::Result<()> {
        if diagnostics.is_empty() {
            return Ok(());
        }
        self.events.diagnostics(diagnostics)?;
        self.events.flush()
    }

    fn observe(
        &mut self,
        now: Instant,
        status: DirectStatus,
        worker_events: &[WorkerEvent],
        counters: DirectCounters,
    ) -> io::Result<()> {
        let previous = self.status.replace(status);
        let mut flush = false;
        if previous.is_none_or(|previous| discriminant(&previous) != discriminant(&status)) {
            self.events.status(now, status)?;
            flush = true;
        }
        for event in worker_events {
            flush |= self.lifecycle(now, *event)?;
        }
        let elapsed_secs = now.saturating_duration_since(self.start).as_secs();
        if elapsed_secs > self.stats_emitted {
            self.stats_emitted = elapsed_secs;
            self.events.stats(
                now,
                counters.underruns,
                counters.outbound_overflows,
                counters.playout_overflows,
                0,
                0,
                counters.receive_errors,
                counters.send_failures,
            )?;
            flush = true;
        }
        if flush {
            self.events.flush()?;
        }
        Ok(())
    }

    fn lifecycle(&mut self, now: Instant, event: WorkerEvent) -> io::Result<bool> {
        match event {
            WorkerEvent::SecureReady {
                attempt_id,
                local_seat,
                peer_muted,
                ..
            } => {
                self.lose_peer(now)?;
                self.connected_attempt = Some(attempt_id);
                self.peer_muted = peer_muted;
                self.events.seat_assigned(now, local_seat)?;
                self.events.peer_connected(now)?;
                if peer_muted {
                    self.events.peer_muted(now, true)?;
                }
                Ok(true)
            }
            WorkerEvent::PeerMuted { attempt_id, muted }
                if self.connected_attempt == Some(attempt_id) && muted != self.peer_muted =>
            {
                self.peer_muted = muted;
                self.events.peer_muted(now, muted)?;
                Ok(true)
            }
            WorkerEvent::Closed { attempt_id } | WorkerEvent::Failed { attempt_id, .. }
                if self.connected_attempt == Some(attempt_id) =>
            {
                self.lose_peer(now)
            }
            WorkerEvent::Waiting { attempt_id }
                if self
                    .connected_attempt
                    .is_some_and(|connected| attempt_id > connected) =>
            {
                self.lose_peer(now)
            }
            _ => Ok(false),
        }
    }

    fn lose_peer(&mut self, now: Instant) -> io::Result<bool> {
        if self.connected_attempt.take().is_none() {
            return Ok(false);
        }
        self.events.peer_lost(now)?;
        Ok(true)
    }
}

fn record(
    session_log: &mut Option<SessionLog>,
    direct: &mut Direct,
    write: impl FnOnce(&mut SessionLog) -> io::Result<()>,
) {
    if let Some(log) = session_log.as_mut()
        && write(log).is_err()
    {
        *session_log = None;
        direct.log_failed = true;
    }
}

fn record_diagnostics(session_log: &mut Option<SessionLog>, direct: &mut Direct) {
    let diagnostics = direct.port.drain_diagnostics();
    record(session_log, direct, |log| log.diagnostics(&diagnostics));
}

struct App {
    mode: VisualMode,
    visualiser: Box<dyn Visualiser>,
    sample_rate: u32,
    consumer: RingConsumer,
    meta: MetaConsumer,
    pairing: Pairing<f32>,
    reference_pairing: Pairing<[f32; 2]>,
    input_latency: Option<Duration>,
    levels: Vec<f32>,
    error: Arc<OnceLock<String>>,
    frozen: bool,
    view: View,
    render_mode: RenderMode,
    playback: Option<PlaybackHandle>,
    output: Option<Output>,
    aec: Option<Aec>,
    direct: Option<Direct>,
    session_log: Option<SessionLog>,
    link_modal: Option<LinkModal>,
}

impl App {
    fn new(
        consumer: RingConsumer,
        meta: MetaConsumer,
        sample_rate: u32,
        error: Arc<OnceLock<String>>,
    ) -> Self {
        let mode = VisualMode::default();
        Self {
            visualiser: Self::adapter(mode, sample_rate),
            mode,
            sample_rate,
            consumer,
            meta,
            pairing: Pairing::default(),
            reference_pairing: Pairing::default(),
            input_latency: None,
            levels: Vec::new(),
            error,
            frozen: false,
            view: View::default(),
            render_mode: RenderMode::Spatial,
            playback: None,
            output: None,
            aec: None,
            direct: None,
            session_log: None,
            link_modal: None,
        }
    }

    fn attach_playback(&mut self, handle: PlaybackHandle) {
        let sample_rate = handle.output_rate();
        self.output = Some(Output {
            visualiser: Self::adapter(self.mode, sample_rate),
            sample_rate,
            levels: Vec::new(),
            state: handle.state(),
            frozen: false,
            latency: None,
        });
        self.playback = Some(handle);
    }

    fn attach_direct(&mut self, mut port: Box<dyn DirectPort>) {
        let status = port.status();
        self.direct = Some(Direct {
            port,
            status,
            message: None,
            log_failed: false,
        });
    }

    fn attach_session_log(&mut self, start: Instant, log: io::Result<EventWriter<Box<dyn Write>>>) {
        match log {
            Ok(events) => self.session_log = Some(SessionLog::new(start, events)),
            Err(_) => {
                if let Some(direct) = &mut self.direct {
                    direct.log_failed = true;
                }
            }
        }
    }

    fn adapter(mode: VisualMode, sample_rate: u32) -> Box<dyn Visualiser> {
        match mode {
            VisualMode::Spectrum => Box::new(SpectrumAnalyser::new(sample_rate, 1)),
            VisualMode::Amplitude => Box::new(AmplitudeMeter::new()),
        }
    }

    fn mic_error(&self) -> bool {
        self.frozen
    }

    fn output_error(&self) -> bool {
        self.output.as_ref().is_some_and(|o| o.frozen)
    }

    fn output_view(&self) -> Option<ui::OutputView<'_>> {
        match (self.playback.as_ref(), self.output.as_ref()) {
            (Some(handle), Some(output)) => Some(ui::OutputView {
                output_device: handle.output_device(),
                levels: &output.levels,
                mode: self.render_mode,
                error: output.frozen,
            }),
            _ => None,
        }
    }

    fn direct_view(&self) -> Option<ui::DirectView> {
        self.direct.as_ref().map(|direct| {
            let message = direct
                .message
                .or(direct.log_failed.then_some(SESSION_LOG_FAILED));
            let mut view = match direct.status {
                DirectStatus::SecurelyConnected {
                    desired_muted,
                    peer_muted,
                    interrupted,
                    local_seat,
                    peer_seat,
                    peer_address,
                } => {
                    let own_seat = local_seat.as_u8();
                    let peer_seat = peer_seat.as_u8();
                    ui::DirectView {
                        state: if interrupted {
                            ui::DirectState::Reconnecting
                        } else {
                            ui::DirectState::SecurelyConnected
                        },
                        message,
                        peer_muted,
                        self_muted: desired_muted,
                        own_seat: Some(own_seat),
                        peer_seat: Some(peer_seat),
                        peer_address: Some(peer_address),
                        direction: heard_direction(Some(own_seat), Some(peer_seat)),
                        accepts_reply: false,
                    }
                }
                status => disconnected_direct_view(
                    disconnected_state(status),
                    message,
                    desired_muted(status),
                ),
            };
            view.accepts_reply = direct.status.reply_enabled();
            view
        })
    }

    fn link_modal(&self, copy: CopyState) -> Option<ui::LinkModalView<'_>> {
        self.link_modal.as_ref().map(|modal| match modal {
            LinkModal::PreparingLink => ui::LinkModalView::PreparingLink,
            LinkModal::ReadOnly(link) => ui::LinkModalView::ReadOnly { link, copy },
            LinkModal::Reply(reply) => ui::LinkModalView::Reply {
                intro: reply_intro(reply.reason),
                code: &reply.code,
                copy,
                minutes_left: minutes_until(reply.expires, Instant::now()),
                strict_router: reply.strict_router,
            },
            LinkModal::CodeEditor(editor) => ui::LinkModalView::CodeEditor {
                title: match editor.purpose {
                    EditorPurpose::Join => "Join",
                    EditorPurpose::Reply => "Paste reply code",
                },
                action: match editor.purpose {
                    EditorPurpose::Join => "join",
                    EditorPurpose::Reply => "connect",
                },
                input: &editor.input,
                cursor: editor.cursor,
                error: editor.error.map(CodeEditorError::message),
            },
        })
    }

    fn error_observable(&self) -> bool {
        self.mic_error()
            || self.error.get().is_some()
            || self.output_error()
            || self
                .playback
                .as_ref()
                .is_some_and(|p| p.state() == PlaybackState::Error)
    }

    fn show_settings(&self) -> bool {
        self.view == View::Settings
    }

    fn latency_view(&self) -> ui::LatencyView {
        let output = self
            .output
            .as_ref()
            .filter(|o| !o.frozen)
            .and_then(|o| o.latency);
        ui::LatencyView {
            input: self.input_latency.map(round_ms),
            output: output.map(round_ms),
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> KeyResult {
        if key.kind != KeyEventKind::Press {
            return KeyResult::continue_without_action();
        }
        if matches!(self.link_modal, Some(LinkModal::CodeEditor(_))) {
            return self.on_editor_key(key.code);
        }

        let mut result = KeyResult::continue_without_action();
        match key.code {
            KeyCode::Char(',') if self.link_modal.is_none() => {
                self.view = match self.view {
                    View::Controls => View::Settings,
                    View::Settings => View::Controls,
                };
            }
            KeyCode::Esc => match self.link_modal.take() {
                Some(LinkModal::ReadOnly(_)) => {
                    result.action = Some(AppAction::CancelClipboard);
                }
                Some(LinkModal::PreparingLink) => {}
                Some(LinkModal::Reply(_)) => {
                    if let Some(direct) = &mut self.direct {
                        direct.port.cancel_join();
                        direct.status = direct.port.status();
                        direct.message = None;
                    }
                    result.action = Some(AppAction::CancelClipboard);
                }
                Some(LinkModal::CodeEditor(_)) => unreachable!("code editor handles Escape"),
                None => self.view = View::Controls,
            },
            KeyCode::Char('v') => {
                if self.view == View::Settings && !self.error_observable() {
                    self.mode = match self.mode {
                        VisualMode::Spectrum => VisualMode::Amplitude,
                        VisualMode::Amplitude => VisualMode::Spectrum,
                    };
                    self.visualiser = Self::adapter(self.mode, self.sample_rate);
                    self.levels = Vec::new();
                    if let Some(output) = &mut self.output {
                        output.visualiser = Self::adapter(self.mode, output.sample_rate);
                        output.levels = Vec::new();
                    }
                }
            }
            KeyCode::Char('e') => {
                if self.view == View::Settings && !self.error_observable() {
                    self.aec = match self.aec.take() {
                        Some(_) => None,
                        None => Some(self.aec_session()),
                    };
                }
            }
            KeyCode::Char('s') => {
                if self.view == View::Settings && !self.error_observable() && self.output.is_some()
                {
                    self.render_mode = match self.render_mode {
                        RenderMode::Spatial => RenderMode::Centred,
                        RenderMode::Centred => RenderMode::Dry,
                        RenderMode::Dry => RenderMode::Spatial,
                    };
                    if let Some(handle) = &self.playback {
                        handle.request_mode(self.render_mode);
                    }
                }
            }
            KeyCode::Char('l') => {
                let Some(direct) = &mut self.direct else {
                    return result;
                };
                if !direct.status.mint_enabled() {
                    direct.message = Some(
                        "A link is unavailable while securely connected. Calls support 2 people.",
                    );
                    return result;
                }
                let minted = direct.port.mint();
                direct.status = direct.port.status();
                record_diagnostics(&mut self.session_log, direct);
                match minted {
                    Ok(None) => {
                        direct.message = None;
                        self.link_modal = Some(LinkModal::PreparingLink);
                    }
                    Ok(Some(link)) => {
                        direct.message = None;
                        record(&mut self.session_log, direct, |log| {
                            log.link_minted(Instant::now(), &link)
                        });
                        self.link_modal = Some(LinkModal::ReadOnly(link.clone()));
                        result.action = Some(AppAction::Copy(link));
                    }
                    Err(MintError::Activation(_)) => {
                        direct.message = Some("Could not start direct-link listening.");
                    }
                    Err(MintError::SecurelyConnected) => {
                        direct.message = Some(
                            "A link is unavailable while securely connected. Calls support 2 people.",
                        );
                    }
                }
            }
            KeyCode::Char('j') => {
                let Some(direct) = &mut self.direct else {
                    return result;
                };
                direct.status = direct.port.status();
                if !direct.status.join_enabled() {
                    direct.message = Some(
                        "Joining is unavailable while securely connected. Calls support 2 people.",
                    );
                    return result;
                }
                direct.message = None;
                self.link_modal = Some(LinkModal::CodeEditor(CodeEditor::default()));
            }
            KeyCode::Char('r') => {
                let accepts_reply = self
                    .direct
                    .as_ref()
                    .is_some_and(|direct| direct.status.reply_enabled());
                if accepts_reply {
                    self.link_modal = Some(LinkModal::CodeEditor(CodeEditor {
                        purpose: EditorPurpose::Reply,
                        ..CodeEditor::default()
                    }));
                }
            }
            KeyCode::Char('c') => {
                if let Some(LinkModal::Reply(reply)) = &self.link_modal {
                    result.action = Some(AppAction::Copy(reply.code.clone()));
                }
            }
            KeyCode::Char('m') => {
                if let Some(direct) = &mut self.direct {
                    let muted = desired_muted(direct.status);
                    match direct.port.set_muted(!muted) {
                        Ok(()) => {
                            direct.status = direct.port.status();
                            direct.message = None;
                        }
                        Err(_) => direct.message = Some("Could not update microphone mute."),
                    }
                }
            }
            KeyCode::Char('q') => result.outcome = Outcome::Quit,
            _ => {}
        }
        result
    }

    fn on_editor_key(&mut self, code: KeyCode) -> KeyResult {
        let mut result = KeyResult::continue_without_action();
        match code {
            KeyCode::Esc => self.link_modal = None,
            KeyCode::Enter => {
                let target = match self.link_modal.as_ref() {
                    Some(LinkModal::CodeEditor(editor)) => editor
                        .input
                        .trim_matches(|character: char| character.is_ascii_whitespace())
                        .to_owned(),
                    _ => unreachable!("code editor remains open"),
                };
                if self.editor_mut().purpose == EditorPurpose::Reply {
                    self.submit_reply(&target);
                    return result;
                }
                let validation = self
                    .direct
                    .as_mut()
                    .map_or(Err(SessionJoinError::InvalidCapability), |direct| {
                        direct.port.validate_join(&target)
                    });
                match validation {
                    Ok(()) => result.action = Some(AppAction::Join(target)),
                    Err(SessionJoinError::InvalidCapability) => {
                        self.editor_mut().error = Some(CodeEditorError::Invalid);
                    }
                    Err(SessionJoinError::SecurelyConnected) => {
                        self.editor_mut().error = Some(CodeEditorError::Connected);
                    }
                    Err(SessionJoinError::Activation(_)) => {
                        unreachable!("validation cannot activate a join")
                    }
                }
            }
            KeyCode::Char(character) => {
                let mut bytes = [0; 4];
                self.editor_mut().insert(character.encode_utf8(&mut bytes));
            }
            KeyCode::Left => self.editor_mut().move_left(),
            KeyCode::Right => self.editor_mut().move_right(),
            KeyCode::Home => self.editor_mut().cursor = 0,
            KeyCode::End => {
                let editor = self.editor_mut();
                editor.cursor = editor.input.len();
            }
            KeyCode::Backspace => self.editor_mut().backspace(),
            KeyCode::Delete => self.editor_mut().delete(),
            _ => {}
        }
        result
    }

    fn on_event(&mut self, event: Event) -> Option<KeyResult> {
        match event {
            Event::Key(key) => Some(self.on_key(key)),
            Event::Paste(value) => Some(self.on_paste(&value)),
            _ => None,
        }
    }

    fn on_paste(&mut self, value: &str) -> KeyResult {
        if let Some(LinkModal::CodeEditor(editor)) = &mut self.link_modal {
            editor.insert(value);
        }
        KeyResult::continue_without_action()
    }

    fn editor_mut(&mut self) -> &mut CodeEditor {
        match self.link_modal.as_mut() {
            Some(LinkModal::CodeEditor(editor)) => editor,
            _ => unreachable!("code editor remains open"),
        }
    }

    fn submit_reply(&mut self, code: &str) {
        let accepted = match &mut self.direct {
            Some(direct) => {
                let accepted = direct.port.accept_reply(code);
                direct.status = direct.port.status();
                record_diagnostics(&mut self.session_log, direct);
                accepted
            }
            None => Err(ReplyError::NotListening),
        };
        match accepted {
            Ok(()) => self.link_modal = None,
            Err(error) => self.editor_mut().error = Some(CodeEditorError::Reply(error)),
        }
    }

    fn activate_join(&mut self, uri: &str) {
        let Some(direct) = &mut self.direct else {
            self.link_modal = None;
            return;
        };
        let result = direct.port.join(uri);
        direct.status = direct.port.status();
        record_diagnostics(&mut self.session_log, direct);
        direct.message = match result {
            Ok(()) => None,
            Err(SessionJoinError::InvalidCapability) => Some("The direct link is invalid."),
            Err(SessionJoinError::SecurelyConnected) => {
                Some("Joining is unavailable while securely connected. Calls support 2 people.")
            }
            Err(SessionJoinError::Activation(_)) => Some("Could not join the direct link."),
        };
        self.link_modal = None;
    }

    fn aec_session(&self) -> Aec {
        match &self.playback {
            Some(handle) => Aec {
                session: Session::playback(
                    self.sample_rate,
                    handle.output_rate(),
                    handle.reference_channels() as u16,
                ),
                fed_by_playback: true,
            },
            None => Aec {
                session: Session::silence(self.sample_rate),
                fed_by_playback: false,
            },
        }
    }

    fn frame(&mut self, bucket_width: usize) -> Option<AppAction> {
        self.frozen = self.frozen || self.error.get().is_some();
        self.latch_output();
        let action = self.refresh_direct(Instant::now());
        self.drain_reference();
        if self.frozen {
            self.input_latency = None;
        } else {
            self.drain_mic();
            self.levels = self.visualiser.tick(bucket_width).to_vec();
        }
        self.drain_output_visual(bucket_width);
        action
    }

    fn refresh_direct(&mut self, now: Instant) -> Option<AppAction> {
        if let Some(direct) = &mut self.direct {
            let status = direct.port.status();
            if status != direct.status {
                direct.message = None;
            }
            direct.status = status;
            if let Some(notice) = direct.port.take_notice() {
                direct.message = Some(notice_message(notice));
            }
            let worker_events = direct.port.drain_events();
            record_diagnostics(&mut self.session_log, direct);
            let counters = direct.port.counters();
            record(&mut self.session_log, direct, |log| {
                log.observe(now, status, &worker_events, counters)
            });
        }
        self.follow_codes(now)
    }

    fn follow_codes(&mut self, now: Instant) -> Option<AppAction> {
        let direct = self.direct.as_mut()?;
        match (&self.link_modal, direct.port.pending_reply()) {
            (Some(LinkModal::Reply(shown)), Some(reply)) if *shown == reply => None,
            (None | Some(LinkModal::Reply(_)), Some(reply)) => {
                let copy = AppAction::Copy(reply.code.clone());
                self.link_modal = Some(LinkModal::Reply(reply));
                Some(copy)
            }
            (Some(LinkModal::Reply(_)), None) => {
                self.link_modal = None;
                None
            }
            (Some(LinkModal::PreparingLink), _) => {
                if let Some(link) = direct.port.link() {
                    record(&mut self.session_log, direct, |log| {
                        log.link_minted(now, &link)
                    });
                    self.link_modal = Some(LinkModal::ReadOnly(link.clone()));
                    return Some(AppAction::Copy(link));
                }
                if !matches!(direct.status, DirectStatus::PreparingLink { .. }) {
                    self.link_modal = None;
                }
                None
            }
            _ => None,
        }
    }

    fn latch_output(&mut self) {
        let (Some(output), Some(playback)) = (&mut self.output, &mut self.playback) else {
            return;
        };
        output.state = playback.state();
        let newly_frozen = !output.frozen && output.state == PlaybackState::Error;
        output.frozen = output.frozen || newly_frozen;
        output.latency = playback.output_latency();
        if newly_frozen
            && let Some(aec) = &mut self.aec
            && aec.fed_by_playback
        {
            *aec = Aec {
                session: Session::silence(self.sample_rate),
                fed_by_playback: false,
            };
        }
    }

    fn drain_reference(&mut self) {
        let Some(playback) = &mut self.playback else {
            return;
        };
        let frozen = self.frozen;
        let session = self
            .aec
            .as_mut()
            .filter(|aec| aec.fed_by_playback && !frozen)
            .map(|aec| &mut aec.session);
        match session {
            Some(session) => {
                // A fault must keep this frame's capture bypassed: a later clean
                // chunk in the same drain would un-latch it, so stop feeding and
                // drain the rest to discard.
                let mut faulted = false;
                self.reference_pairing.drain(
                    &mut playback.reference_meta,
                    &mut playback.reference,
                    |chunk, attribution| {
                        if !faulted {
                            faulted = session.push_reference(chunk, attribution);
                        }
                    },
                );
            }
            None => {
                self.reference_pairing.drain(
                    &mut playback.reference_meta,
                    &mut playback.reference,
                    |_, _| {},
                );
            }
        }
    }

    fn drain_mic(&mut self) {
        let visualiser = &mut self.visualiser;
        let direct = &mut self.direct;
        let outcome = match &mut self.aec {
            Some(aec) => {
                let session = &mut aec.session;
                let mut processed = Vec::new();
                let outcome =
                    self.pairing
                        .drain(&mut self.meta, &mut self.consumer, |chunk, attribution| {
                            session.push_capture(chunk, attribution, &mut processed);
                        });
                visualiser.push_samples(&processed);
                if let Some(direct) = direct.as_mut()
                    && direct.port.push_samples(&processed).is_err()
                {
                    direct.message = Some("The direct media worker failed.");
                }
                outcome
            }
            None => self
                .pairing
                .drain(&mut self.meta, &mut self.consumer, |chunk, _| {
                    visualiser.push_samples(chunk);
                    if let Some(direct) = direct.as_mut()
                        && direct.port.push_samples(chunk).is_err()
                    {
                        direct.message = Some("The direct media worker failed.");
                    }
                }),
        };
        if outcome.discontinuity {
            self.input_latency = None;
        } else if let Some(entry) = outcome.oldest {
            self.input_latency = Some(entry.device_latency + entry.instant.elapsed());
        }
    }

    fn drain_output_visual(&mut self, bucket_width: usize) {
        let (Some(output), Some(playback)) = (&mut self.output, &mut self.playback) else {
            return;
        };
        if !output.frozen {
            let mut buf = [0.0f32; DRAIN_BUF];
            loop {
                let n = playback.drain_visual(&mut buf);
                if n == 0 {
                    break;
                }
                output.visualiser.push_samples(&buf[..n]);
            }
            output.levels = output.visualiser.tick(bucket_width).to_vec();
        }
    }
}

fn disconnected_state(status: DirectStatus) -> ui::DirectState {
    match status {
        DirectStatus::Idle { .. } => ui::DirectState::Idle,
        DirectStatus::PreparingLink { .. } => ui::DirectState::PreparingLink,
        DirectStatus::Listening { .. } => ui::DirectState::Listening,
        DirectStatus::LinkStale { .. } => ui::DirectState::LinkStale,
        DirectStatus::Connecting { .. } => ui::DirectState::Connecting,
        DirectStatus::AwaitingPaste { .. } => ui::DirectState::AwaitingPaste,
        DirectStatus::SecurelyConnected { .. } => ui::DirectState::SecurelyConnected,
        DirectStatus::Relistening { .. } => ui::DirectState::Relistening,
        DirectStatus::Redialling { .. } => ui::DirectState::Redialling,
        DirectStatus::Unreachable { .. } => ui::DirectState::Unreachable,
        DirectStatus::Rejected { .. } => ui::DirectState::Rejected,
        DirectStatus::TimedOut { .. } => ui::DirectState::TimedOut,
        DirectStatus::RoomFull { .. } => ui::DirectState::RoomFull,
        DirectStatus::CallEnded { .. } => ui::DirectState::CallEnded,
    }
}

fn reply_intro(reason: ReplyReason) -> &'static str {
    match reason {
        ReplyReason::NoDirectRoute => "Send this reply code to the person who invited you:",
        ReplyReason::ConnectionFailed => {
            "Could not connect. Send this new code to the person who invited you:"
        }
        ReplyReason::NetworkChanged => {
            "Your network changed. Send this new code to the person who invited you:"
        }
    }
}

fn notice_message(notice: Notice) -> &'static str {
    match notice {
        Notice::LinkFailed => "Could not start direct-link listening.",
        Notice::GuestNotReached => {
            "Could not reach your guest. Paste their code again, or ask for a new one."
        }
        Notice::NobodyConnected => "Nobody used your code in time. Join again for a new one.",
        Notice::NoPublicAddress => {
            "Could not find your public address. People outside your network may not be able to join. Press l for a new link to try again."
        }
        Notice::LinkStale => "Your network changed. Press l to share a new link.",
    }
}

fn disconnected_direct_view(
    state: ui::DirectState,
    message: Option<&'static str>,
    self_muted: bool,
) -> ui::DirectView {
    ui::DirectView {
        state,
        message,
        peer_muted: false,
        self_muted,
        own_seat: None,
        peer_seat: None,
        peer_address: None,
        direction: None,
        accepts_reply: false,
    }
}

fn desired_muted(status: DirectStatus) -> bool {
    match status {
        DirectStatus::Idle { desired_muted }
        | DirectStatus::PreparingLink { desired_muted }
        | DirectStatus::LinkStale { desired_muted }
        | DirectStatus::AwaitingPaste { desired_muted }
        | DirectStatus::CallEnded { desired_muted }
        | DirectStatus::Listening { desired_muted }
        | DirectStatus::Connecting { desired_muted }
        | DirectStatus::SecurelyConnected { desired_muted, .. }
        | DirectStatus::Relistening { desired_muted }
        | DirectStatus::Redialling { desired_muted }
        | DirectStatus::Unreachable { desired_muted }
        | DirectStatus::Rejected { desired_muted }
        | DirectStatus::TimedOut { desired_muted }
        | DirectStatus::RoomFull { desired_muted } => desired_muted,
    }
}

fn minutes_until(deadline: Instant, now: Instant) -> u64 {
    deadline
        .saturating_duration_since(now)
        .as_secs()
        .div_ceil(60)
}

fn round_ms(latency: Duration) -> u64 {
    ((latency.as_micros() + 500) / 1000) as u64
}

// relative_azimuth asserts distinct seats < 6, so only resolved, differing seats reach it.
fn heard_direction(own: Option<u8>, peer: Option<u8>) -> Option<&'static str> {
    match (own, peer) {
        (Some(own), Some(peer)) if own != peer => Some(relative_azimuth(own, peer).label()),
        _ => None,
    }
}

struct BracketedPasteGuard<W: Write> {
    writer: W,
}

impl<W: Write> BracketedPasteGuard<W> {
    fn new(mut writer: W) -> io::Result<Self> {
        if let Err(error) = writer.execute(EnableBracketedPaste) {
            let _ = writer.execute(DisableBracketedPaste);
            return Err(error);
        }
        Ok(Self { writer })
    }
}

impl<W: Write> Drop for BracketedPasteGuard<W> {
    fn drop(&mut self) {
        let _ = self.writer.execute(DisableBracketedPaste);
    }
}

trait ClipboardPort {
    fn copy(&mut self, link: String) -> Pin<Box<dyn Future<Output = ()> + '_>>;
    fn cancel(&mut self) -> Pin<Box<dyn Future<Output = Result<(), CopyFailure>> + '_>>;
}

impl ClipboardPort for Clipboard {
    fn copy(&mut self, link: String) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        Box::pin(async move { self.copy(&link).await })
    }

    fn cancel(&mut self) -> Pin<Box<dyn Future<Output = Result<(), CopyFailure>> + '_>> {
        Box::pin(async move { self.cancel().await })
    }
}

async fn execute_action(action: AppAction, app: &mut App, clipboard: &mut impl ClipboardPort) {
    match action {
        AppAction::Copy(link) => clipboard.copy(link).await,
        AppAction::CancelClipboard => {
            let _ = clipboard.cancel().await;
        }
        AppAction::Join(uri) => match clipboard.cancel().await {
            Ok(()) => app.activate_join(&uri),
            Err(_) => app.editor_mut().error = Some(CodeEditorError::ClipboardCleanup),
        },
    }
}

async fn finish(
    result: Result<()>,
    app: &mut App,
    clipboard: &mut impl ClipboardPort,
) -> Result<()> {
    let clipboard_cleanup = clipboard.cancel().await;
    let shutdown = match app.direct.take() {
        Some(direct) => {
            let Diagnosed { value, diagnostics } = direct.port.shutdown();
            if let Some(log) = app.session_log.as_mut() {
                let _ = log.diagnostics(&diagnostics);
            }
            value
        }
        None => Ok(()),
    };
    if let Some(log) = app.session_log.as_mut() {
        let _ = log.events.flush();
    }
    match (result, clipboard_cleanup, shutdown) {
        (Err(error), _, _) => Err(error),
        (Ok(()), Err(error), _) => Err(anyhow::anyhow!(
            "Could not confirm clipboard cleanup: {error}"
        )),
        (Ok(()), Ok(()), Ok(())) => Ok(()),
        (Ok(()), Ok(()), Err(error)) => Err(anyhow::anyhow!(
            "Could not shut down the direct session: {error}."
        )),
    }
}

pub async fn run(
    mut terminal: DefaultTerminal,
    capture: Capture,
    playback: Playback,
    direct: DirectSession,
    start: Instant,
    session_log: io::Result<EventWriter<Box<dyn Write>>>,
) -> Result<()> {
    let Capture {
        stream: _stream,
        consumer,
        meta,
        sample_rate,
        device_name,
        error,
    } = capture;
    let Playback {
        stream: _playback_stream,
        handle: playback_handle,
    } = playback;
    let mut app = App::new(consumer, meta, sample_rate, error);
    app.attach_playback(playback_handle);
    app.attach_direct(Box::new(direct));
    app.attach_session_log(start, session_log);
    let mut clipboard = Clipboard::new();
    let _bracketed_paste = match BracketedPasteGuard::new(io::stdout()) {
        Ok(guard) => guard,
        Err(error) => return finish(Err(error.into()), &mut app, &mut clipboard).await,
    };
    let mut ticker = interval(FRAME);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut events = EventStream::new();

    let result = async {
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let size = terminal.size()?;
                    let area = Rect::new(0, 0, size.width, size.height);
                    let bucket_width = ui::visual_content(ui::panels(area).visual).width as usize;
                    if let Some(action) = app.frame(bucket_width) {
                        execute_action(action, &mut app, &mut clipboard).await;
                    }
                    let mic_error = app.mic_error();
                    let show_settings = app.show_settings();
                    let latency = app.latency_view();
                    let aec = app.aec.is_some();
                    let output = app.output_view();
                    let direct = app.direct_view();
                    let link_modal = app.link_modal(clipboard.state());
                    terminal.draw(|frame| {
                        ui::render(
                            frame,
                            &app.levels,
                            app.mode,
                            &device_name,
                            mic_error,
                            show_settings,
                            output,
                            direct,
                            latency,
                            aec,
                            link_modal,
                        )
                    })?;
                }
                Some(event) = events.next() => {
                    let Some(key_result) = app.on_event(event?) else {
                        continue;
                    };
                    if let Some(action) = key_result.action {
                        execute_action(action, &mut app, &mut clipboard).await;
                    }
                    if key_result.outcome == Outcome::Quit {
                        return Ok(());
                    }
                }
            }
        }
    }
    .await;

    finish(result, &mut app, &mut clipboard).await
}

#[cfg(test)]
mod tests {
    use super::{
        App, AppAction, BracketedPasteGuard, CodeEditor, CodeEditorError, KeyResult, LinkModal,
        Outcome, View,
    };
    use crate::audio::batch::{BatchMeta, Feed};
    use crate::audio::playback::{
        PlaybackHandle, PlaybackState, RenderMode, Renderer, test_playback,
        test_playback_with_modes,
    };
    use crate::clipboard::{CopyFailure, CopyState};
    use crate::dsp::spectrum::{SpectrumAnalyser, effective_buckets};
    use crate::dsp::{VisualMode, Visualiser};
    use crate::headless::events::EventWriter;
    use crate::net::direct::{
        BootstrapResult, Diagnosed, Diagnostic, DirectCounters, DirectError, DirectSeat,
        DirectStatus, JoinError, MintError, Notice, PendingReply, ReplyError, ReplyReason,
        SessionJoinError, Stamped, WorkerError, WorkerErrorCategory, WorkerEvent, WorkerExit,
    };
    use crate::tuning::{DECAY_S, FPS, fft_length};
    use crate::ui;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ringbuf::HeapRb;
    use ringbuf::traits::{Observer, Producer, Split};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io::{self, Write};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    const RATE: u32 = 48_000;
    const WINDOW: usize = fft_length(RATE);
    const WIDTH: usize = 24;
    const META_CAP: usize = 64;
    const VALID_URI: &str = "resonance://join/AgJ_AAABG1nAqAEC__8BAcCoAQIXcMsAcQUXcSAhIiMkJSYnKCkqKywtLi8wMTIzNDU2Nzg5Ojs8PT4_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const PEER_ADDRESS: std::net::SocketAddr = std::net::SocketAddr::V4(
        std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 7000),
    );

    fn mic_rig_with(
        sample_cap: usize,
        meta_cap: usize,
        error: Arc<OnceLock<String>>,
    ) -> (Feed<f32>, App) {
        let (producer, consumer) = HeapRb::<f32>::new(sample_cap).split();
        let (meta_producer, meta) = HeapRb::<BatchMeta>::new(meta_cap).split();
        let app = App::new(consumer, meta, RATE, error);
        (Feed::new(producer, meta_producer), app)
    }

    fn mic_rig(sample_cap: usize) -> (Feed<f32>, App) {
        mic_rig_with(sample_cap, META_CAP, Arc::new(OnceLock::new()))
    }

    fn push_mic(feed: &mut Feed<f32>, samples: &[f32]) {
        push_mic_at(feed, samples, Instant::now(), Duration::ZERO);
    }

    fn push_mic_at(feed: &mut Feed<f32>, samples: &[f32], instant: Instant, latency: Duration) {
        feed.push(samples.iter().copied(), instant, latency);
    }

    fn transition(start: View, key: KeyEvent) -> (View, Outcome) {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = start;
        let outcome = app.on_key(key).outcome;
        (app.view, outcome)
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn default_view_is_controls() {
        let (_mic, app) = mic_rig(WINDOW);
        assert_eq!(app.view, View::Controls);
    }

    #[test]
    fn default_mode_is_spectrum() {
        let (_mic, app) = mic_rig(WINDOW);
        assert_eq!(app.mode, VisualMode::Spectrum);
    }

    #[test]
    fn press_comma_toggles_between_views() {
        assert_eq!(
            transition(View::Controls, press(KeyCode::Char(','))),
            (View::Settings, Outcome::Continue)
        );
        assert_eq!(
            transition(View::Settings, press(KeyCode::Char(','))),
            (View::Controls, Outcome::Continue)
        );
    }

    #[test]
    fn press_esc_selects_controls_from_either_view() {
        assert_eq!(
            transition(View::Controls, press(KeyCode::Esc)),
            (View::Controls, Outcome::Continue)
        );
        assert_eq!(
            transition(View::Settings, press(KeyCode::Esc)),
            (View::Controls, Outcome::Continue)
        );
    }

    #[test]
    fn press_q_quits_without_changing_view() {
        assert_eq!(
            transition(View::Controls, press(KeyCode::Char('q'))),
            (View::Controls, Outcome::Quit)
        );
        assert_eq!(
            transition(View::Settings, press(KeyCode::Char('q'))),
            (View::Settings, Outcome::Quit)
        );
    }

    #[test]
    fn press_other_key_continues_unchanged() {
        assert_eq!(
            transition(View::Controls, press(KeyCode::Char('x'))),
            (View::Controls, Outcome::Continue)
        );
        assert_eq!(
            transition(View::Settings, press(KeyCode::Char('x'))),
            (View::Settings, Outcome::Continue)
        );
    }

    #[test]
    fn repeat_and_release_of_recognised_keys_are_inert() {
        for code in [KeyCode::Char(','), KeyCode::Esc, KeyCode::Char('q')] {
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                for start in [View::Controls, View::Settings] {
                    let key = KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind);
                    assert_eq!(
                        transition(start, key),
                        (start, Outcome::Continue),
                        "{code:?} {kind:?} from {start:?} must be inert"
                    );
                }
            }
        }
    }

    fn bin_sine(k: usize, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| 0.7 * (std::f32::consts::TAU * k as f32 * i as f32 / WINDOW as f32).sin())
            .collect()
    }

    fn peak(levels: &[f32]) -> usize {
        levels
            .iter()
            .cloned()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap()
            .0
    }

    fn fresh_peak(k: usize) -> usize {
        let (mut mic, mut app) = mic_rig(WINDOW);
        push_mic(&mut mic, &bin_sine(k, WINDOW));
        app.frame(WIDTH);
        peak(&app.levels)
    }

    #[test]
    fn frame_drains_whole_backlog_then_holds_latest_window() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, 2 * WINDOW));
        push_mic(&mut mic, &bin_sine(50, WINDOW));
        assert_eq!(app.consumer.occupied_len(), 3 * WINDOW);

        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "one frame must consume the whole backlog"
        );
        let bucket = peak(&app.levels);
        assert_eq!(
            bucket,
            fresh_peak(50),
            "window must hold the latest samples"
        );
        assert_ne!(bucket, fresh_peak(21), "earlier backlog must not win");
        let attacked = app.levels[bucket];
        assert!(attacked > 0.0);

        push_mic(&mut mic, &vec![0.0; WINDOW]);
        app.frame(WIDTH);
        let decayed = app.levels[bucket];
        let alpha = 0.1f32.powf(1.0 / (FPS as f32 * DECAY_S));
        assert!(
            (decayed - alpha * attacked).abs() < 1e-4,
            "second frame should decay ({decayed}) not re-attack ({attacked})"
        );
    }

    #[test]
    fn zero_width_frame_still_drains_the_ring() {
        let (mut mic, mut app) = mic_rig(2 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, WINDOW));

        app.frame(0);
        assert_eq!(app.consumer.occupied_len(), 0);
        assert!(app.levels.is_empty(), "analyser idles without a tick");
    }

    #[test]
    fn error_slot_freezes_levels_and_stops_draining() {
        let error = Arc::new(OnceLock::new());
        let (mut mic, mut app) = mic_rig_with(4 * WINDOW, META_CAP, error.clone());
        push_mic(&mut mic, &bin_sine(21, WINDOW));

        app.frame(WIDTH);
        assert!(!app.mic_error());
        let attacked = app.levels.clone();

        push_mic(&mut mic, &vec![0.0; WINDOW]);
        app.frame(WIDTH);
        let frozen = app.levels.clone();
        assert!(
            frozen.iter().any(|&l| l > 0.0),
            "levels must be non-zero before the freeze"
        );
        assert_ne!(
            frozen, attacked,
            "freeze must start mid-decay so a stray tick would move the levels"
        );

        error.set("stream died".to_string()).unwrap();

        for _ in 0..2 {
            push_mic(&mut mic, &bin_sine(50, WINDOW));
            let backlog = app.consumer.occupied_len();
            app.frame(WIDTH);
            assert!(app.mic_error());
            assert_eq!(
                app.levels, frozen,
                "levels must be bit-identical after the freeze"
            );
            assert_eq!(
                app.consumer.occupied_len(),
                backlog,
                "a frozen app must not drain the ring"
            );
        }
    }

    #[test]
    fn settings_v_toggles_mode_both_directions() {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = View::Settings;

        assert_eq!(app.mode, VisualMode::Spectrum);
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Spectrum);
    }

    #[test]
    fn settings_v_swaps_adapter_behaviourally() {
        const WIDE: usize = 900;
        assert!(
            WIDE > effective_buckets(WIDE, RATE),
            "width must exceed the spectrum cap"
        );

        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        app.view = View::Settings;

        app.frame(WIDE);
        assert_eq!(app.levels.len(), effective_buckets(WIDE, RATE));
        assert!(
            app.levels.iter().cloned().fold(0.0f32, f32::max) > 0.0,
            "spectrum must attack the pushed signal"
        );

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);
        app.frame(WIDE);
        assert_eq!(
            app.levels.len(),
            WIDE,
            "amplitude returns exactly width levels"
        );
        assert!(app.levels.iter().all(|&l| l == 0.0));

        push_mic(&mut mic, &vec![0.2f32; WINDOW]);
        app.frame(WIDE);
        assert!(app.levels.iter().any(|&l| l > 0.0));

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Spectrum);
        app.frame(WIDE);
        assert_eq!(app.levels.len(), effective_buckets(WIDE, RATE));
        assert!(
            app.levels.iter().all(|&l| l == 0.0),
            "a fresh cold spectrum adapter with no samples must be all zero"
        );

        app.on_key(press(KeyCode::Char('v')));
        app.frame(WIDE);
        assert_eq!(app.levels.len(), WIDE);
        assert!(
            app.levels.iter().all(|&l| l == 0.0),
            "a fresh amplitude adapter must have empty history"
        );
    }

    #[test]
    fn v_in_controls_is_inert() {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        app.view = View::Controls;

        let outcome = app.on_key(press(KeyCode::Char('v'))).outcome;
        assert_eq!(outcome, Outcome::Continue);
        assert_eq!(app.view, View::Controls);
        assert_eq!(
            app.mode,
            VisualMode::Amplitude,
            "v in Controls must not reset mode"
        );
    }

    #[test]
    fn v_repeat_and_release_are_inert_in_both_views() {
        for start in [View::Controls, View::Settings] {
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                let (_mic, mut app) = mic_rig(WINDOW);
                app.view = View::Settings;
                app.on_key(press(KeyCode::Char('v')));
                app.view = start;
                let key = KeyEvent::new_with_kind(KeyCode::Char('v'), KeyModifiers::NONE, kind);
                let outcome = app.on_key(key).outcome;
                assert_eq!(outcome, Outcome::Continue);
                assert_eq!(
                    app.view, start,
                    "{kind:?} from {start:?} must not change view"
                );
                assert_eq!(
                    app.mode,
                    VisualMode::Amplitude,
                    "{kind:?} from {start:?} must not reset mode"
                );
            }
        }
    }

    #[test]
    fn v_after_latch_is_inert() {
        let error = Arc::new(OnceLock::new());
        let (mut mic, mut app) = mic_rig_with(4 * WINDOW, META_CAP, error.clone());
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        app.view = View::Controls;

        app.frame(WIDTH);
        assert!(app.levels.iter().any(|&l| l > 0.0));

        error.set("stream died".to_string()).unwrap();
        app.frame(WIDTH);
        assert!(app.frozen);
        let frozen = app.levels.clone();

        app.on_key(press(KeyCode::Char(',')));
        assert_eq!(
            app.view,
            View::Settings,
            "the view still opens after the latch"
        );

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(
            app.mode,
            VisualMode::Amplitude,
            "v must not reset mode once frozen"
        );
        app.frame(WIDTH);
        assert_eq!(
            app.levels, frozen,
            "frozen levels and adapter state must remain latched"
        );
    }

    #[test]
    fn frozen_amplitude_mode_neither_drains_nor_ticks() {
        let error = Arc::new(OnceLock::new());
        let (mut mic, mut app) = mic_rig_with(8 * WINDOW, META_CAP, error.clone());
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);

        push_mic(&mut mic, &vec![0.05f32; WINDOW]);
        app.frame(WIDTH);
        assert!(
            app.levels.iter().any(|&l| l > 0.0),
            "amplitude levels must be non-zero before the freeze"
        );
        let frozen = app.levels.clone();

        error.set("stream died".to_string()).unwrap();
        push_mic(&mut mic, &vec![0.9f32; WINDOW]);
        let backlog = app.consumer.occupied_len();
        app.frame(WIDTH);
        assert!(app.frozen);
        assert_eq!(
            app.levels, frozen,
            "amplitude levels must be bit-identical after the freeze"
        );
        assert_eq!(
            app.consumer.occupied_len(),
            backlog,
            "a frozen amplitude app must not drain the ring"
        );
    }

    #[test]
    fn amplitude_mode_frame_drains_whole_backlog() {
        let (mut mic, mut app) = mic_rig(8 * WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);

        push_mic(&mut mic, &vec![0.3f32; 3 * WINDOW]);
        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "an amplitude-mode frame must drain the whole backlog"
        );
    }

    fn playback_handle(samples: Vec<f32>) -> (PlaybackHandle, Renderer) {
        test_playback(samples, 1, 1, 48_000, 4096, 4096, "Speakers")
    }

    fn app_with_playback(samples: Vec<f32>) -> (App, Renderer) {
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, renderer) = playback_handle(samples);
        app.attach_playback(handle);
        (app, renderer)
    }

    #[test]
    fn output_view_carries_only_output_presentation() {
        let (app, _renderer) = app_with_playback(vec![0.1, 0.2]);
        let view = app.output_view().unwrap();
        assert_eq!(view.output_device, "Speakers");
        assert!(view.levels.is_empty());
        assert_eq!(view.mode, RenderMode::Spatial);
        assert!(!view.error);
    }

    fn state(app: &App) -> PlaybackState {
        app.playback.as_ref().unwrap().state()
    }

    fn start_output(app: &App) {
        app.playback.as_ref().unwrap().request_play();
    }

    fn app_with_error(error: Arc<OnceLock<String>>) -> App {
        let (_mic, mut app) = mic_rig_with(WINDOW, META_CAP, error);
        let (handle, _renderer) = playback_handle(vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        app.attach_playback(handle);
        app
    }

    fn requested_mode(app: &App) -> RenderMode {
        app.playback.as_ref().unwrap().requested_mode()
    }

    #[test]
    fn settings_s_switches_the_rendered_audio() {
        let frames = 2_000;
        let (_mic, mut app) = mic_rig(WINDOW);
        let (handle, mut renderer) = test_playback_with_modes(
            vec![0.8; frames * 2],
            vec![0.2; frames * 2],
            vec![0.5; frames * 2],
            2,
            48_000,
            8192,
            8192,
            "Speakers",
        );
        app.attach_playback(handle);
        app.view = View::Settings;

        start_output(&app);
        let mut out = [9.0f32; 2];
        renderer.render(&mut out);
        assert_eq!(out, [0.2, 0.2], "output starts in spatial");

        app.on_key(press(KeyCode::Char('s')));
        let fade = 480;
        let mut rest = vec![9.0f32; (fade + 2) * 2];
        renderer.render(&mut rest);
        let first = rest[0];
        assert!(
            0.2 < first && first < 0.5,
            "the switch crossfades rather than jumping: {first}"
        );
        assert_eq!(
            rest[rest.len() - 2..],
            [0.5, 0.5],
            "pressing s in settings lands the audio on centred"
        );
    }

    #[test]
    fn settings_s_cycles_render_mode_and_wraps() {
        let (mut app, _renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4]);
        app.view = View::Settings;
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Centred);
        assert_eq!(requested_mode(&app), RenderMode::Centred);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Dry);
        assert_eq!(requested_mode(&app), RenderMode::Dry);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial, "the cycle wraps");
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_in_controls_is_inert() {
        let (mut app, _renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4]);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Centred);
        app.view = View::Controls;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(
            app.render_mode,
            RenderMode::Centred,
            "s in Controls must not cycle or reset the mode"
        );
        assert_eq!(requested_mode(&app), RenderMode::Centred);
    }

    #[test]
    fn s_inert_when_mic_error_observed_before_frame() {
        let error = Arc::new(OnceLock::new());
        let mut app = app_with_error(error.clone());
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        assert!(!app.mic_error(), "no frame has latched the error yet");
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_inert_after_a_latched_mic_error() {
        let error = Arc::new(OnceLock::new());
        let mut app = app_with_error(error.clone());
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        app.frame(WIDTH);
        assert!(app.mic_error());
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_inert_under_an_output_error() {
        let (mut app, _renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4]);
        app.view = View::Settings;
        app.playback.as_ref().unwrap().fail();
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_on_mic_only_is_inert() {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert!(app.playback.is_none());
    }

    #[test]
    fn s_in_a_call_cycles_render_mode_and_requests_on_the_handle() {
        let (mut app, _renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4]);
        app.view = View::Settings;

        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Centred);
        assert_eq!(requested_mode(&app), RenderMode::Centred);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Dry);
        assert_eq!(requested_mode(&app), RenderMode::Dry);

        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial, "the cycle wraps");
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_in_a_call_is_inert_in_controls() {
        let (mut app, _renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4]);
        app.view = View::Controls;
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_in_a_call_is_inert_under_observable_error() {
        let error = Arc::new(OnceLock::new());
        let (_mic, mut app) = mic_rig_with(WINDOW, META_CAP, error.clone());
        let (playback, _renderer) = playback_handle(vec![0.1, 0.2, 0.3, 0.4]);
        app.attach_playback(playback);
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        app.on_key(press(KeyCode::Char('s')));
        assert_eq!(app.render_mode, RenderMode::Spatial);
        assert_eq!(requested_mode(&app), RenderMode::Spatial);
    }

    #[test]
    fn s_repeat_and_release_are_inert() {
        for start in [View::Controls, View::Settings] {
            for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                let (mut app, _renderer) = app_with_playback(vec![0.1, 0.2, 0.3, 0.4]);
                app.view = View::Settings;
                app.on_key(press(KeyCode::Char('s')));
                assert_eq!(app.render_mode, RenderMode::Centred);
                app.view = start;
                let key = KeyEvent::new_with_kind(KeyCode::Char('s'), KeyModifiers::NONE, kind);
                app.on_key(key);
                assert_eq!(
                    app.render_mode,
                    RenderMode::Centred,
                    "{kind:?} from {start:?} must not cycle or reset the mode"
                );
                assert_eq!(requested_mode(&app), RenderMode::Centred);
            }
        }
    }

    fn app_with_sources(
        output_rate: u32,
        output_samples: Vec<f32>,
        visual_capacity: usize,
    ) -> (App, Feed<f32>, Renderer, Arc<OnceLock<String>>) {
        let error = Arc::new(OnceLock::new());
        let (feed, mut app) = mic_rig_with(8 * WINDOW, META_CAP, error.clone());
        let (handle, renderer) = test_playback(
            output_samples,
            1,
            1,
            output_rate,
            visual_capacity,
            visual_capacity,
            "Speakers",
        );
        handle.request_play();
        app.attach_playback(handle);
        (app, feed, renderer, error)
    }

    fn output_levels(app: &App) -> Vec<f32> {
        app.output.as_ref().unwrap().levels.clone()
    }

    fn drain_output(app: &mut App) -> usize {
        let mut total = 0;
        let mut buf = [0.0f32; 256];
        loop {
            let n = app.playback.as_mut().unwrap().drain_visual(&mut buf);
            if n == 0 {
                break;
            }
            total += n;
        }
        total
    }

    fn tone(k: usize) -> Vec<f32> {
        (0..WINDOW)
            .map(|i| 0.06 * (std::f32::consts::TAU * k as f32 * i as f32 / WINDOW as f32).sin())
            .collect()
    }

    #[test]
    fn frame_drains_both_input_and_output_rings() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, 4 * WINDOW), 8 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, 2 * WINDOW));
        let mut out = vec![0.0f32; 3 * WINDOW];
        renderer.render(&mut out);

        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "one frame must drain the whole input ring"
        );
        assert_eq!(
            drain_output(&mut app),
            0,
            "one frame must drain the whole output ring"
        );
    }

    #[test]
    fn output_spectrum_returns_to_zero_after_silence() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, WINDOW), 8 * WINDOW);
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "output spectrum must attack the pushed tone"
        );

        for _ in 0..(4 * FPS as usize) {
            let mut silence = vec![0.0f32; WINDOW];
            renderer.render(&mut silence);
            app.frame(WIDTH);
        }
        let peak = output_levels(&app).iter().cloned().fold(0.0f32, f32::max);
        assert!(
            peak < 1e-3,
            "ended-silence must decay the output spectrum back to zero, got {peak}"
        );
    }

    #[test]
    fn output_amplitude_returns_to_zero_after_silence() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; WINDOW], 8 * WINDOW);
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);

        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "output amplitude must attack"
        );

        for _ in 0..(WIDTH + 2) {
            let mut silence = vec![0.0f32; WINDOW];
            renderer.render(&mut silence);
            app.frame(WIDTH);
        }
        assert!(
            output_levels(&app).iter().all(|&l| l == 0.0),
            "ended-silence must scroll the output amplitude history back to zero"
        );
    }

    #[test]
    fn output_adapter_analyses_at_output_rate_not_input_rate() {
        const OUTPUT_RATE: u32 = 44_100;
        assert_ne!(RATE, OUTPUT_RATE);
        let signal = tone(23);
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(OUTPUT_RATE, signal.clone(), 8 * WINDOW);
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let observed = peak(&output_levels(&app));

        let mut correct = SpectrumAnalyser::new(OUTPUT_RATE, effective_buckets(WIDTH, OUTPUT_RATE));
        Visualiser::push_samples(&mut correct, &signal);
        let correct_peak = peak(Visualiser::tick(&mut correct, WIDTH));

        let mut wrong = SpectrumAnalyser::new(RATE, effective_buckets(WIDTH, RATE));
        Visualiser::push_samples(&mut wrong, &signal);
        let wrong_peak = peak(Visualiser::tick(&mut wrong, WIDTH));

        assert_ne!(
            correct_peak, wrong_peak,
            "the tone must land in different buckets at the two rates"
        );
        assert_eq!(
            observed, correct_peak,
            "output adapter must analyse at the output rate"
        );
        assert_ne!(
            observed, wrong_peak,
            "output adapter must not analyse at the input rate"
        );
    }

    #[test]
    fn settings_v_swaps_both_adapters_cold() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; WINDOW], 8 * WINDOW);
        app.view = View::Settings;
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert!(app.levels.iter().any(|&l| l > 0.0));
        assert!(output_levels(&app).iter().any(|&l| l > 0.0));

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude);
        app.frame(WIDTH);
        assert_eq!(app.levels.len(), WIDTH);
        assert_eq!(output_levels(&app).len(), WIDTH);
        assert!(
            app.levels.iter().all(|&l| l == 0.0),
            "input adapter must be replaced cold"
        );
        assert!(
            output_levels(&app).iter().all(|&l| l == 0.0),
            "output adapter must be replaced cold"
        );
    }

    #[test]
    fn mic_failure_freezes_input_and_leaves_output_live() {
        let (mut app, mut mic, mut renderer, error) =
            app_with_sources(RATE, bin_sine(21, 8 * WINDOW), 16 * WINDOW);
        push_mic(&mut mic, &bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let input_attacked = app.levels.clone();
        assert!(input_attacked.iter().any(|&l| l > 0.0));
        assert!(output_levels(&app).iter().any(|&l| l > 0.0));

        error.set("mic died".to_string()).unwrap();
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mic_backlog = app.consumer.occupied_len();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);

        app.frame(WIDTH);
        assert!(app.mic_error());
        assert!(!app.output_error());
        assert_eq!(app.levels, input_attacked, "input frozen bit-identical");
        assert_eq!(
            app.consumer.occupied_len(),
            mic_backlog,
            "frozen input must retain its backlog"
        );
        assert_eq!(drain_output(&mut app), 0, "live output must drain fully");
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "output must stay live"
        );
    }

    #[test]
    fn output_failure_freezes_output_and_leaves_mic_live() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, 8 * WINDOW), 16 * WINDOW);
        push_mic(&mut mic, &bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let output_attacked = output_levels(&app);
        assert!(output_attacked.iter().any(|&l| l > 0.0));
        assert!(app.levels.iter().any(|&l| l > 0.0));

        app.playback.as_ref().unwrap().fail();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);
        push_mic(&mut mic, &bin_sine(21, WINDOW));

        app.frame(WIDTH);
        assert!(app.output_error());
        assert!(!app.mic_error());
        assert_eq!(
            output_levels(&app),
            output_attacked,
            "output frozen bit-identical"
        );
        assert_eq!(
            drain_output(&mut app),
            WINDOW,
            "frozen output must retain its backlog"
        );
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "live input must drain fully"
        );
        assert!(app.levels.iter().any(|&l| l > 0.0), "input must stay live");
    }

    #[test]
    fn both_sources_latch_independently() {
        let (mut app, mut mic, mut renderer, error) =
            app_with_sources(RATE, bin_sine(21, 8 * WINDOW), 16 * WINDOW);
        push_mic(&mut mic, &bin_sine(50, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        let input_attacked = app.levels.clone();
        let output_attacked = output_levels(&app);

        error.set("mic died".to_string()).unwrap();
        app.playback.as_ref().unwrap().fail();
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mic_backlog = app.consumer.occupied_len();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);

        app.frame(WIDTH);
        assert!(app.mic_error() && app.output_error());
        assert_eq!(app.levels, input_attacked);
        assert_eq!(output_levels(&app), output_attacked);
        assert_eq!(app.consumer.occupied_len(), mic_backlog);
        assert_eq!(drain_output(&mut app), WINDOW);
    }

    #[test]
    fn v_inert_when_output_error_observed_before_frame() {
        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        app.view = View::Settings;
        assert_eq!(app.mode, VisualMode::Spectrum);
        app.playback.as_ref().unwrap().fail();
        assert!(!app.output_error(), "no frame has latched the error yet");
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(
            app.mode,
            VisualMode::Spectrum,
            "v must be inert under an observable but unlatched output error"
        );
    }

    #[test]
    fn v_inert_when_mic_error_observed_before_frame() {
        let error = Arc::new(OnceLock::new());
        let (_mic, mut app) = mic_rig_with(WINDOW, META_CAP, error.clone());
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        assert!(!app.mic_error(), "no frame has latched the error yet");
        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(
            app.mode,
            VisualMode::Spectrum,
            "v must be inert under an observable but unlatched mic error"
        );
    }

    #[test]
    fn v_then_mic_failure_freezes_empty_new_mode_input() {
        let (mut app, mut mic, mut renderer, error) =
            app_with_sources(RATE, vec![0.3f32; 8 * WINDOW], 16 * WINDOW);
        app.view = View::Settings;
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert_eq!(app.mode, VisualMode::Spectrum);
        let warm_input = app.levels.clone();
        assert!(warm_input.iter().any(|&l| l > 0.0), "spectrum input warmed");
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "spectrum output warmed"
        );

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude, "v must swap successfully");

        error.set("mic died".to_string()).unwrap();
        let mut out2 = vec![0.0f32; WINDOW];
        renderer.render(&mut out2);
        app.frame(WIDTH);

        assert!(app.mic_error());
        assert!(!app.output_error());
        assert!(
            app.levels.is_empty(),
            "failed mic must freeze empty new-mode levels, not {} old spectrum bars",
            warm_input.len()
        );
        assert_eq!(
            output_levels(&app).len(),
            WIDTH,
            "healthy output is coherent amplitude"
        );
        assert!(
            output_levels(&app).iter().any(|&l| l > 0.0),
            "healthy output stays live"
        );
    }

    #[test]
    fn v_then_output_failure_freezes_empty_new_mode_output() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 8 * WINDOW], 16 * WINDOW);
        app.view = View::Settings;
        push_mic(&mut mic, &bin_sine(21, WINDOW));
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert_eq!(app.mode, VisualMode::Spectrum);
        let warm_output = output_levels(&app);
        assert!(app.levels.iter().any(|&l| l > 0.0), "spectrum input warmed");
        assert!(
            warm_output.iter().any(|&l| l > 0.0),
            "spectrum output warmed"
        );

        app.on_key(press(KeyCode::Char('v')));
        assert_eq!(app.mode, VisualMode::Amplitude, "v must swap successfully");

        app.playback.as_ref().unwrap().fail();
        push_mic(&mut mic, &vec![0.2f32; WINDOW]);
        app.frame(WIDTH);

        assert!(app.output_error());
        assert!(!app.mic_error());
        assert!(
            output_levels(&app).is_empty(),
            "failed output must freeze empty new-mode levels, not {} old spectrum bars",
            warm_output.len()
        );
        assert_eq!(
            app.levels.len(),
            WIDTH,
            "healthy input is coherent amplitude"
        );
        assert!(
            app.levels.iter().any(|&l| l > 0.0),
            "healthy input stays live"
        );
    }

    #[test]
    fn output_error_view_defers_to_the_next_frame() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, bin_sine(21, 8 * WINDOW), 16 * WINDOW);
        let mut out = vec![0.0f32; WINDOW];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert!(!app.output_view().unwrap().error);
        let prior_levels = output_levels(&app);
        assert!(prior_levels.iter().any(|&l| l > 0.0));

        app.playback.as_ref().unwrap().fail();
        assert_eq!(state(&app), PlaybackState::Error, "live state has failed");
        assert!(
            !app.output_view().unwrap().error,
            "the rendered error must hold its per-frame snapshot"
        );
        assert_eq!(
            output_levels(&app),
            prior_levels,
            "levels must not move between frames"
        );

        app.frame(WIDTH);
        assert!(app.output_view().unwrap().error);
        assert!(app.output_error());
    }

    #[test]
    fn view_output_is_none_once_the_error_frame_latches() {
        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        let handle = app.playback.as_ref().unwrap();
        handle.publish_output_latency(Duration::from_millis(12));
        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(12));

        app.playback.as_ref().unwrap().fail();
        app.frame(WIDTH);
        assert!(
            app.playback.as_ref().unwrap().output_latency().is_some(),
            "the handle still returns a value"
        );
        assert_eq!(app.latency_view().output, None);
    }

    #[test]
    fn publication_after_frame_does_not_alter_the_prepared_view() {
        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        app.playback
            .as_ref()
            .unwrap()
            .publish_output_latency(Duration::from_millis(12));
        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(12));

        app.playback
            .as_ref()
            .unwrap()
            .publish_output_latency(Duration::from_millis(99));
        assert_eq!(
            app.latency_view().output,
            Some(12),
            "the view reads the per-frame snapshot, not the live atomic"
        );

        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(99));
    }

    #[test]
    fn view_output_is_none_without_playback() {
        let (_mic, app) = mic_rig(WINDOW);
        assert_eq!(app.latency_view().output, None);
        assert_eq!(app.latency_view().input, None);
    }

    #[test]
    fn latency_rounds_to_the_nearest_millisecond() {
        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        app.playback
            .as_ref()
            .unwrap()
            .publish_output_latency(Duration::from_micros(12_400));
        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(12));

        app.playback
            .as_ref()
            .unwrap()
            .publish_output_latency(Duration::from_micros(12_500));
        app.frame(WIDTH);
        assert_eq!(app.latency_view().output, Some(13));
    }

    #[test]
    fn in_latency_brackets_the_oldest_paired_batch() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let t = Instant::now() - Duration::from_millis(100);
        let d = Duration::from_millis(50);
        push_mic_at(&mut mic, &bin_sine(21, 480), t, d);

        let before = Instant::now();
        app.frame(WIDTH);
        let after = Instant::now();

        let latency = app.input_latency.unwrap();
        assert!(latency >= d + before.duration_since(t));
        assert!(latency <= d + after.duration_since(t));
    }

    #[test]
    fn in_latency_reports_the_oldest_batch_under_backlog() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let t_old = Instant::now() - Duration::from_millis(200);
        let d_old = Duration::from_millis(50);
        push_mic_at(&mut mic, &bin_sine(21, 480), t_old, d_old);
        let t_new = Instant::now();
        push_mic_at(&mut mic, &bin_sine(21, 480), t_new, Duration::ZERO);

        let before = Instant::now();
        app.frame(WIDTH);
        let after = Instant::now();

        let latency = app.input_latency.unwrap();
        assert!(latency >= d_old + before.duration_since(t_old));
        assert!(latency <= d_old + after.duration_since(t_old));
        assert!(
            latency > after.duration_since(t_new),
            "a newest-batch figure would sit below the oldest batch's age"
        );
    }

    #[test]
    fn zero_drain_frames_hold_the_previous_in_latency() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        push_mic(&mut mic, &bin_sine(21, 480));
        app.frame(WIDTH);
        let held = app.input_latency;
        assert!(held.is_some());

        app.frame(WIDTH);
        assert_eq!(app.input_latency, held);
    }

    #[test]
    fn discontinuity_clears_in_latency_until_a_clean_frame() {
        let (mut mic, mut app) = mic_rig(512);
        push_mic(&mut mic, &vec![0.1f32; 600]);
        app.frame(WIDTH);
        assert!(
            app.input_latency.is_some(),
            "the partial batch itself still pairs cleanly"
        );

        push_mic(&mut mic, &vec![0.1f32; 100]);
        app.frame(WIDTH);
        assert_eq!(app.input_latency, None, "the loss lands on the next entry");

        push_mic(&mut mic, &vec![0.1f32; 100]);
        app.frame(WIDTH);
        assert!(app.input_latency.is_some(), "a clean frame recovers");
    }

    #[test]
    fn resync_after_lost_metadata_recovers_without_misattribution() {
        let (mut mic, mut app) = mic_rig_with(8 * WINDOW, 1, Arc::new(OnceLock::new()));
        let t_a = Instant::now() - Duration::from_millis(50);
        push_mic_at(&mut mic, &vec![0.1f32; 480], t_a, Duration::from_millis(10));
        push_mic(&mut mic, &vec![0.2f32; 480]);

        app.frame(WIDTH);
        assert!(app.input_latency.is_some(), "older pair drains normally");
        assert_eq!(
            app.consumer.occupied_len(),
            480,
            "orphans wait for the next entry"
        );

        push_mic(&mut mic, &vec![0.3f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.input_latency, None,
            "an orphan drain must not report a latency"
        );
        assert_eq!(
            app.consumer.occupied_len(),
            0,
            "orphans and the flagged batch both drain to the visualiser"
        );

        let t_d = Instant::now() - Duration::from_millis(30);
        let d_d = Duration::from_millis(5);
        push_mic_at(&mut mic, &vec![0.4f32; 480], t_d, d_d);
        let before = Instant::now();
        app.frame(WIDTH);
        let after = Instant::now();
        let latency = app.input_latency.expect("a fully paired frame recovers");
        assert!(latency >= d_d + before.duration_since(t_d));
        assert!(latency <= d_d + after.duration_since(t_d));
    }

    #[test]
    fn latched_mic_error_clears_in_latency() {
        let error = Arc::new(OnceLock::new());
        let (mut mic, mut app) = mic_rig_with(4 * WINDOW, META_CAP, error.clone());
        push_mic(&mut mic, &bin_sine(21, 480));
        app.frame(WIDTH);
        assert!(app.input_latency.is_some());

        error.set("stream died".to_string()).unwrap();
        app.frame(WIDTH);
        assert_eq!(app.input_latency, None);
    }

    #[test]
    fn samples_beyond_metadata_coverage_wait_for_their_entry() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        let held = app.input_latency;

        mic.samples.push_slice(&vec![0.2f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.consumer.occupied_len(),
            480,
            "samples beyond coverage must wait for their metadata"
        );
        assert_eq!(app.input_latency, held);

        let entry = BatchMeta {
            instant: Instant::now(),
            device_latency: Duration::ZERO,
            admitted: 480,
            start_total: mic.total,
            discontinuity: false,
        };
        mic.meta.try_push(entry).unwrap();
        mic.total += 480;
        app.frame(WIDTH);
        assert_eq!(app.consumer.occupied_len(), 0);
        assert!(app.input_latency.is_some());
    }

    struct TapVisualiser(Rc<RefCell<Vec<f32>>>);

    impl Visualiser for TapVisualiser {
        fn push_samples(&mut self, samples: &[f32]) {
            self.0.borrow_mut().extend_from_slice(samples);
        }

        fn tick(&mut self, _width: usize) -> &[f32] {
            &[]
        }
    }

    fn tap_visualiser(app: &mut App) -> Rc<RefCell<Vec<f32>>> {
        let sink = Rc::new(RefCell::new(Vec::new()));
        app.visualiser = Box::new(TapVisualiser(sink.clone()));
        sink
    }

    fn enable_aec(app: &mut App) {
        let view = app.view;
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        app.view = view;
        assert!(app.aec.is_some(), "enabling must build a session");
    }

    fn ramp(len: usize) -> Vec<f32> {
        (0..len).map(|i| i as f32 / len as f32).collect()
    }

    #[test]
    fn a_playback_echo_cancels_through_the_app_pipeline() {
        const FRAME: usize = 480;
        const FRAMES_FED: usize = 600;
        const TAIL: usize = 20;
        const ECHO_DELAY: usize = FRAME;
        const ECHO_GAIN: f32 = 0.5;

        let mut lcg: u64 = 0x2545_F491_4F6C_DD1D;
        let noise: Vec<f32> = (0..FRAMES_FED * FRAME)
            .map(|_| {
                lcg = lcg
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                0.25 * (((lcg >> 33) as f32 / (1u64 << 30) as f32) - 1.0)
            })
            .collect();

        let (mut app, mut mic, mut renderer, _error) = app_with_sources(RATE, noise, 8 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);

        let mut echo_energy = 0.0f64;
        let mut delay_line = vec![0.0f32; ECHO_DELAY];
        for i in 0..FRAMES_FED {
            let mut out = [0.0f32; FRAME];
            renderer.render(&mut out);
            delay_line.extend_from_slice(&out);
            let echo: Vec<f32> = delay_line.drain(..FRAME).map(|s| ECHO_GAIN * s).collect();
            push_mic(&mut mic, &echo);
            app.frame(WIDTH);
            if i >= FRAMES_FED - TAIL {
                echo_energy += echo
                    .iter()
                    .map(|&s| f64::from(s) * f64::from(s))
                    .sum::<f64>();
            }
        }

        let seen = tap.borrow();
        let out_tail = &seen[seen.len() - TAIL * FRAME..];
        let out_energy: f64 = out_tail.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        assert!(
            out_energy < 0.10 * echo_energy,
            "an echo of playback must cancel end to end: out {out_energy}, echo {echo_energy}"
        );
    }

    #[test]
    fn aec_defaults_off_and_e_toggles_it_in_settings() {
        let (_mic, mut app) = mic_rig(WINDOW);
        assert!(app.aec.is_none());
        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_some());
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none());
    }

    #[test]
    fn e_is_inert_in_controls_and_on_repeat_or_release() {
        let (_mic, mut app) = mic_rig(WINDOW);
        app.view = View::Controls;
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none(), "e in Controls must be inert");

        app.view = View::Settings;
        for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
            let key = KeyEvent::new_with_kind(KeyCode::Char('e'), KeyModifiers::NONE, kind);
            app.on_key(key);
            assert!(app.aec.is_none(), "{kind:?} must be inert");
        }
    }

    #[test]
    fn e_is_inert_under_latched_and_observable_errors() {
        let error = Arc::new(OnceLock::new());
        let (_mic, mut app) = mic_rig_with(WINDOW, META_CAP, error.clone());
        app.view = View::Settings;
        error.set("mic died".to_string()).unwrap();
        app.on_key(press(KeyCode::Char('e')));
        assert!(
            app.aec.is_none(),
            "e must be inert under an observable but unlatched mic error"
        );
        app.frame(WIDTH);
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none(), "e must be inert after the latch");

        let (mut app, _mic, _renderer, _error) =
            app_with_sources(RATE, vec![0.1f32; WINDOW], 8 * WINDOW);
        app.view = View::Settings;
        app.playback.as_ref().unwrap().fail();
        app.on_key(press(KeyCode::Char('e')));
        assert!(
            app.aec.is_none(),
            "e must be inert under an observable but unlatched output error"
        );
    }

    #[test]
    fn aec_holds_back_the_ten_ms_remainder() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);

        push_mic(&mut mic, &vec![0.1f32; 513]);
        app.frame(WIDTH);
        assert_eq!(
            tap.borrow().len(),
            480,
            "10 ms framing must hold 33 samples back"
        );
    }

    #[test]
    fn toggling_aec_off_restores_the_direct_path_byte_identically() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);
        push_mic(&mut mic, &vec![0.1f32; 513]);
        app.frame(WIDTH);

        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none());

        let direct = ramp(100);
        push_mic(&mut mic, &direct);
        app.frame(WIDTH);
        let seen = tap.borrow();
        assert_eq!(&seen[seen.len() - 100..], direct.as_slice());
    }

    #[test]
    fn toggling_aec_off_and_on_discards_the_staged_remainder() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);
        push_mic(&mut mic, &vec![0.1f32; 513]);
        app.frame(WIDTH);
        assert_eq!(tap.borrow().len(), 480, "33 samples staged");

        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_some(), "back on with a cold session");

        push_mic(&mut mic, &vec![0.2f32; 447]);
        app.frame(WIDTH);
        assert_eq!(
            tap.borrow().len(),
            480,
            "a stale remainder would have completed a frame and emitted 480 more"
        );

        push_mic(&mut mic, &[0.2f32; 33]);
        app.frame(WIDTH);
        assert_eq!(tap.borrow().len(), 960, "447 + 33 completes the next frame");
    }

    #[test]
    fn output_failure_swaps_to_a_silence_session_and_discards_queued_reference() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 8 * WINDOW);
        enable_aec(&mut app);
        assert!(app.aec.as_ref().unwrap().fed_by_playback);
        let tap = tap_visualiser(&mut app);

        let mut out = vec![0.0f32; 1024];
        renderer.render(&mut out);
        assert!(
            app.playback.as_ref().unwrap().reference.occupied_len() > 0,
            "non-zero reference is queued"
        );

        app.playback.as_ref().unwrap().fail();
        app.frame(WIDTH);

        let aec = app.aec.as_ref().unwrap();
        assert!(!aec.fed_by_playback, "the session must be silence-sourced");
        assert_eq!(
            aec.session.staged_reference_len(),
            0,
            "queued reference must never reach the rebuilt session"
        );
        assert_eq!(
            app.playback.as_ref().unwrap().reference.occupied_len(),
            0,
            "the reference ring must drain fully"
        );

        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        assert_eq!(tap.borrow().len(), 480, "the mic view stays live");
    }

    #[test]
    fn orphan_reference_bypasses_that_frames_capture_byte_identically() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 16 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);

        for _ in 0..65 {
            let mut out = [0.0f32; 16];
            renderer.render(&mut out);
        }
        app.frame(WIDTH);

        let mut out = [0.0f32; 16];
        renderer.render(&mut out);

        let capture = ramp(480);
        push_mic(&mut mic, &capture);
        app.frame(WIDTH);
        assert_eq!(
            tap.borrow().as_slice(),
            capture.as_slice(),
            "the lost-metadata frame must bypass byte-identically"
        );
        assert_eq!(app.aec.as_ref().unwrap().session.processed_frames(), 0);

        let mut out = [0.0f32; 16];
        renderer.render(&mut out);
        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.aec.as_ref().unwrap().session.processed_frames(),
            1,
            "processing resumes on the next clean input"
        );
    }

    #[test]
    fn e_toggles_during_live_output() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 16 * WINDOW);
        let tap = tap_visualiser(&mut app);
        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        app.frame(WIDTH);
        assert_eq!(state(&app), PlaybackState::Playing);

        app.view = View::Settings;
        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.as_ref().unwrap().fed_by_playback);

        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.aec.as_ref().unwrap().session.processed_frames(),
            1,
            "live reference must feed the session enabled mid-playback"
        );

        app.on_key(press(KeyCode::Char('e')));
        assert!(app.aec.is_none());
        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        let direct = ramp(100);
        push_mic(&mut mic, &direct);
        app.frame(WIDTH);
        let seen = tap.borrow();
        assert_eq!(
            &seen[seen.len() - 100..],
            direct.as_slice(),
            "off mid-playback restores the direct path"
        );
        assert_eq!(
            app.playback.as_ref().unwrap().reference.occupied_len(),
            0,
            "the reference ring still drains with aec off"
        );
    }

    #[test]
    fn both_errors_with_aec_on_swap_to_silence_and_stop_feeding() {
        let (mut app, mut mic, mut renderer, error) =
            app_with_sources(RATE, bin_sine(21, 4 * WINDOW), 16 * WINDOW);
        enable_aec(&mut app);
        assert!(app.aec.as_ref().unwrap().fed_by_playback);
        push_mic(&mut mic, &bin_sine(50, 480));
        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        app.frame(WIDTH);

        error.set("mic died".to_string()).unwrap();
        app.playback.as_ref().unwrap().fail();
        let mut out2 = [0.0f32; 512];
        renderer.render(&mut out2);
        push_mic(&mut mic, &bin_sine(21, 480));
        let mic_backlog = app.consumer.occupied_len();
        app.frame(WIDTH);

        assert!(app.mic_error() && app.output_error());
        let aec = app.aec.as_ref().unwrap();
        assert!(
            !aec.fed_by_playback,
            "the output failure must swap to a silence source"
        );
        assert_eq!(aec.session.staged_reference_len(), 0);
        assert_eq!(
            app.consumer.occupied_len(),
            mic_backlog,
            "the frozen mic keeps its backlog"
        );
        assert_eq!(
            app.playback.as_ref().unwrap().reference.occupied_len(),
            0,
            "the reference ring drains to discard"
        );
    }

    #[test]
    fn a_mid_drain_reference_fault_bypasses_that_frames_capture() {
        let (mut app, mut mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 16 * WINDOW);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);

        // Five queued callbacks: the fourth chunk trips the backlog valve mid-drain,
        // the fifth is clean and must not un-latch the bypass within the same frame.
        for _ in 0..5 {
            let mut out = [0.0f32; 512];
            renderer.render(&mut out);
        }
        let capture = ramp(480);
        push_mic(&mut mic, &capture);
        app.frame(WIDTH);
        assert_eq!(
            tap.borrow().as_slice(),
            capture.as_slice(),
            "a mid-backlog fault must still bypass this frame's capture byte-identically"
        );
        assert_eq!(app.aec.as_ref().unwrap().session.processed_frames(), 0);

        let mut out = [0.0f32; 512];
        renderer.render(&mut out);
        push_mic(&mut mic, &vec![0.1f32; 480]);
        app.frame(WIDTH);
        assert_eq!(
            app.aec.as_ref().unwrap().session.processed_frames(),
            1,
            "processing resumes on the next frame's clean reference"
        );
    }

    #[test]
    fn a_latched_mic_error_stops_feeding_the_session_reference() {
        let (mut app, _mic, mut renderer, error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 8 * WINDOW);
        enable_aec(&mut app);

        error.set("mic died".to_string()).unwrap();
        for _ in 0..13 {
            let mut out = vec![0.0f32; 512];
            renderer.render(&mut out);
            app.frame(WIDTH);
        }
        assert!(app.mic_error());
        let aec = app.aec.as_ref().unwrap();
        assert_eq!(
            aec.session.staged_reference_len(),
            0,
            "a frozen mic must not accumulate reference into the session"
        );
        assert_eq!(
            app.playback.as_ref().unwrap().reference.occupied_len(),
            0,
            "the ring still drains to discard"
        );
    }

    #[test]
    fn reference_rings_drain_every_frame_with_aec_off() {
        let (mut app, _mic, mut renderer, _error) =
            app_with_sources(RATE, vec![0.3f32; 4 * WINDOW], 8 * WINDOW);
        assert!(app.aec.is_none());
        let mut out = vec![0.0f32; 1024];
        renderer.render(&mut out);
        assert!(app.playback.as_ref().unwrap().reference.occupied_len() > 0);

        app.frame(WIDTH);
        assert_eq!(app.playback.as_ref().unwrap().reference.occupied_len(), 0);
        assert_eq!(
            app.playback.as_ref().unwrap().reference_meta.occupied_len(),
            0
        );
    }

    struct FakeDirectState {
        mint_result: Option<Result<String, MintError>>,
        cached_link: Option<String>,
        activations: usize,
        validations: usize,
        join_results: VecDeque<Result<(), SessionJoinError>>,
        join_targets: Vec<String>,
        status: DirectStatus,
        pushed: Vec<f32>,
        mute_requests: Vec<bool>,
        push_error: Option<WorkerError>,
        mute_error: Option<WorkerError>,
        shutdown_error: Option<WorkerError>,
        counters: DirectCounters,
        events: Vec<WorkerEvent>,
        diagnostics: Vec<Stamped>,
        final_diagnostics: Vec<Stamped>,
        order: Arc<std::sync::Mutex<Vec<&'static str>>>,
        hold_mint: bool,
        pasted: Vec<String>,
        paste_result: Result<(), ReplyError>,
        reply: Option<PendingReply>,
        cancelled: usize,
        notice: Option<Notice>,
    }

    #[derive(Clone)]
    struct FakeDirectControl(Arc<std::sync::Mutex<FakeDirectState>>);

    impl FakeDirectControl {
        fn activations(&self) -> usize {
            self.0.lock().unwrap().activations
        }

        fn validations(&self) -> usize {
            self.0.lock().unwrap().validations
        }

        fn join_targets(&self) -> Vec<String> {
            self.0.lock().unwrap().join_targets.clone()
        }

        fn set_status(&self, status: DirectStatus) {
            self.0.lock().unwrap().status = status;
        }

        fn set_join_results(
            &self,
            results: impl IntoIterator<Item = Result<(), SessionJoinError>>,
        ) {
            self.0.lock().unwrap().join_results = results.into_iter().collect();
        }

        fn pushed(&self) -> Vec<f32> {
            self.0.lock().unwrap().pushed.clone()
        }

        fn mute_requests(&self) -> Vec<bool> {
            self.0.lock().unwrap().mute_requests.clone()
        }

        fn fail_push(&self, error: WorkerError) {
            self.0.lock().unwrap().push_error = Some(error);
        }

        fn fail_mute(&self, error: WorkerError) {
            self.0.lock().unwrap().mute_error = Some(error);
        }

        fn fail_shutdown(&self, error: WorkerError) {
            self.0.lock().unwrap().shutdown_error = Some(error);
        }

        fn set_counters(&self, counters: DirectCounters) {
            self.0.lock().unwrap().counters = counters;
        }

        fn push_diagnostic(&self, diagnostic: Diagnostic) {
            self.0
                .lock()
                .unwrap()
                .diagnostics
                .push(Stamped::now(diagnostic));
        }

        fn publish(&self, event: WorkerEvent) {
            self.0.lock().unwrap().events.push(event);
        }

        fn finish_with(&self, diagnostic: Diagnostic) {
            self.0
                .lock()
                .unwrap()
                .final_diagnostics
                .push(Stamped::now(diagnostic));
        }
    }

    struct FakeDirect(Arc<std::sync::Mutex<FakeDirectState>>);

    impl super::DirectPort for FakeDirect {
        fn mint(&mut self) -> Result<Option<String>, MintError> {
            let mut state = self.0.lock().unwrap();
            if let Some(link) = &state.cached_link {
                return Ok(Some(link.clone()));
            }
            if state.hold_mint {
                state.status = DirectStatus::PreparingLink {
                    desired_muted: false,
                };
                return Ok(None);
            }
            state.activations += 1;
            let result = state.mint_result.take().expect("fake mint result");
            if let Ok(link) = &result {
                state.cached_link = Some(link.clone());
                state.status = DirectStatus::Listening {
                    desired_muted: super::desired_muted(state.status),
                };
            }
            result.map(Some)
        }

        fn link(&self) -> Option<String> {
            self.0.lock().unwrap().cached_link.clone()
        }

        fn accept_reply(&mut self, code: &str) -> Result<(), ReplyError> {
            let mut state = self.0.lock().unwrap();
            state.pasted.push(code.to_owned());
            state.paste_result
        }

        fn pending_reply(&self) -> Option<PendingReply> {
            self.0.lock().unwrap().reply.clone()
        }

        fn cancel_join(&mut self) {
            let mut state = self.0.lock().unwrap();
            state.cancelled += 1;
            state.reply = None;
            state.status = DirectStatus::Idle {
                desired_muted: false,
            };
        }

        fn take_notice(&mut self) -> Option<Notice> {
            self.0.lock().unwrap().notice.take()
        }

        fn validate_join(&self, uri: &str) -> Result<(), SessionJoinError> {
            let mut state = self.0.lock().unwrap();
            state.validations += 1;
            state.order.lock().unwrap().push("validate");
            if uri != VALID_URI {
                return Err(SessionJoinError::InvalidCapability);
            }
            if matches!(state.status, DirectStatus::SecurelyConnected { .. }) {
                return Err(SessionJoinError::SecurelyConnected);
            }
            Ok(())
        }

        fn join(&mut self, uri: &str) -> Result<(), SessionJoinError> {
            let mut state = self.0.lock().unwrap();
            if uri != VALID_URI {
                return Err(SessionJoinError::InvalidCapability);
            }
            if matches!(state.status, DirectStatus::SecurelyConnected { .. }) {
                return Err(SessionJoinError::SecurelyConnected);
            }
            state.order.lock().unwrap().push("worker join");
            state.cached_link = None;
            state.join_targets.push(uri.to_owned());
            let muted = super::desired_muted(state.status);
            let result = state.join_results.pop_front().unwrap_or(Ok(()));
            state.status = if result.is_ok() {
                DirectStatus::Connecting {
                    desired_muted: muted,
                }
            } else {
                DirectStatus::Idle {
                    desired_muted: muted,
                }
            };
            result
        }

        fn status(&mut self) -> DirectStatus {
            self.0.lock().unwrap().status
        }

        fn push_samples(&mut self, samples: &[f32]) -> Result<(), WorkerError> {
            let mut state = self.0.lock().unwrap();
            state.pushed.extend_from_slice(samples);
            state.push_error.map_or(Ok(()), Err)
        }

        fn set_muted(&mut self, muted: bool) -> Result<(), WorkerError> {
            let mut state = self.0.lock().unwrap();
            state.mute_requests.push(muted);
            let previous = state.status;
            state.status = match state.status {
                status @ (DirectStatus::PreparingLink { .. }
                | DirectStatus::LinkStale { .. }
                | DirectStatus::AwaitingPaste { .. }
                | DirectStatus::CallEnded { .. }) => status,
                DirectStatus::Idle { .. } => DirectStatus::Idle {
                    desired_muted: muted,
                },
                DirectStatus::Listening { .. } => DirectStatus::Listening {
                    desired_muted: muted,
                },
                DirectStatus::Connecting { .. } => DirectStatus::Connecting {
                    desired_muted: muted,
                },
                DirectStatus::SecurelyConnected {
                    peer_muted,
                    local_seat,
                    peer_seat,
                    peer_address,
                    ..
                } => DirectStatus::SecurelyConnected {
                    interrupted: false,
                    desired_muted: muted,
                    peer_muted,
                    local_seat,
                    peer_seat,
                    peer_address,
                },
                DirectStatus::Relistening { .. } => DirectStatus::Relistening {
                    desired_muted: muted,
                },
                DirectStatus::Redialling { .. } => DirectStatus::Redialling {
                    desired_muted: muted,
                },
                DirectStatus::Unreachable { .. } => DirectStatus::Unreachable {
                    desired_muted: muted,
                },
                DirectStatus::Rejected { .. } => DirectStatus::Rejected {
                    desired_muted: muted,
                },
                DirectStatus::TimedOut { .. } => DirectStatus::TimedOut {
                    desired_muted: muted,
                },
                DirectStatus::RoomFull { .. } => DirectStatus::RoomFull {
                    desired_muted: muted,
                },
            };
            if let Some(error) = state.mute_error {
                state.status = previous;
                return Err(error);
            }
            Ok(())
        }

        fn counters(&self) -> DirectCounters {
            self.0.lock().unwrap().counters
        }

        fn drain_events(&mut self) -> Vec<WorkerEvent> {
            std::mem::take(&mut self.0.lock().unwrap().events)
        }

        fn drain_diagnostics(&mut self) -> Vec<Stamped> {
            std::mem::take(&mut self.0.lock().unwrap().diagnostics)
        }

        fn shutdown(self: Box<Self>) -> Diagnosed<Result<(), WorkerError>> {
            let mut state = self.0.lock().unwrap();
            state.order.lock().unwrap().push("direct shutdown");
            Diagnosed {
                value: state.shutdown_error.map_or(Ok(()), Err),
                diagnostics: std::mem::take(&mut state.final_diagnostics),
            }
        }
    }

    fn fake_direct(
        status: DirectStatus,
        mint_result: Option<Result<String, MintError>>,
        order: Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) -> (Box<dyn super::DirectPort>, FakeDirectControl) {
        let state = Arc::new(std::sync::Mutex::new(FakeDirectState {
            mint_result,
            cached_link: None,
            activations: 0,
            validations: 0,
            join_results: VecDeque::new(),
            join_targets: Vec::new(),
            status,
            pushed: Vec::new(),
            mute_requests: Vec::new(),
            push_error: None,
            mute_error: None,
            shutdown_error: None,
            counters: DirectCounters::default(),
            events: Vec::new(),
            diagnostics: Vec::new(),
            final_diagnostics: Vec::new(),
            order,
            hold_mint: false,
            pasted: Vec::new(),
            paste_result: Ok(()),
            reply: None,
            cancelled: 0,
            notice: None,
        }));
        (
            Box::new(FakeDirect(state.clone())),
            FakeDirectControl(state),
        )
    }

    fn app_with_direct(
        status: DirectStatus,
        mint_result: Option<Result<String, MintError>>,
    ) -> (App, FakeDirectControl) {
        let (_mic, mut app) = mic_rig(4 * WINDOW);
        let (direct, control) = fake_direct(
            status,
            mint_result,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        );
        app.attach_direct(direct);
        (app, control)
    }

    fn open_join_editor(app: &mut App) {
        let result = app.on_key(press(KeyCode::Char('j')));
        assert_eq!(result, KeyResult::continue_without_action());
        assert!(matches!(app.link_modal, Some(LinkModal::CodeEditor(_))));
    }

    fn join_editor(app: &App) -> &CodeEditor {
        match app.link_modal.as_ref() {
            Some(LinkModal::CodeEditor(editor)) => editor,
            _ => panic!("join editor expected"),
        }
    }

    #[test]
    fn app_action_and_key_result_debug_redact_capabilities() {
        let sentinel = "resonance://join/SENTINEL-PRIVATE-CAPABILITY";
        for (action, expected) in [
            (
                AppAction::Copy(sentinel.to_string()),
                "Copy(<redacted capability>)",
            ),
            (
                AppAction::Join(sentinel.to_string()),
                "Join(<redacted capability>)",
            ),
        ] {
            let action_debug = format!("{action:?}");
            assert_eq!(action_debug, expected);
            assert!(!action_debug.contains(sentinel));
        }

        let result = KeyResult {
            outcome: Outcome::Continue,
            action: Some(AppAction::Join(sentinel.to_string())),
        };
        let result_debug = format!("{result:?}");
        assert_eq!(
            result_debug,
            "KeyResult { outcome: Continue, action: Some(Join(<redacted capability>)) }"
        );
        assert!(!result_debug.contains(sentinel));
    }

    #[test]
    fn idle_l_mints_once_and_returns_the_full_link_modal_and_copy_action() {
        let link = "resonance://join/full-private-test-link";
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok(link.to_string())),
        );

        let first = app.on_key(press(KeyCode::Char('l')));
        let repeated = app.on_key(press(KeyCode::Char('l')));

        assert_eq!(first.action, Some(AppAction::Copy(link.to_string())));
        assert_eq!(repeated.action, first.action);
        assert!(matches!(
            app.link_modal.as_ref(),
            Some(LinkModal::ReadOnly(modal_link)) if modal_link == link
        ));
        assert_eq!(fake.activations(), 1);
        assert_eq!(app.direct_view().unwrap().state, ui::DirectState::Listening);
    }

    #[test]
    fn invalid_join_submission_after_mint_preserves_role_and_stays_editable() {
        let link = "resonance://join/full-private-test-link";
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok(link.to_string())),
        );
        app.on_key(press(KeyCode::Char('l')));
        app.on_key(press(KeyCode::Char('j')));
        app.on_key(press(KeyCode::Char('x')));

        let result = app.on_key(press(KeyCode::Enter));

        assert_eq!(result.action, None);
        let LinkModal::CodeEditor(editor) = app.link_modal.as_ref().unwrap() else {
            panic!("invalid input must remain in the join editor")
        };
        assert_eq!(editor.input, "x");
        assert_eq!(editor.cursor, 1);
        assert_eq!(editor.error, Some(CodeEditorError::Invalid));
        assert_eq!(fake.activations(), 1);
        assert_eq!(fake.validations(), 1);
        assert!(fake.join_targets().is_empty());

        assert_eq!(app.on_key(press(KeyCode::Esc)).action, None);
        let repeated = app.on_key(press(KeyCode::Char('l')));
        assert_eq!(repeated.action, Some(AppAction::Copy(link.to_owned())));
        assert_eq!(fake.activations(), 1);
    }

    #[test]
    fn join_editor_routes_typing_and_utf8_cursor_edits_on_char_boundaries() {
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        open_join_editor(&mut app);
        app.on_event(Event::Paste("aé日z".to_owned())).unwrap();

        for code in [
            KeyCode::Home,
            KeyCode::Right,
            KeyCode::Right,
            KeyCode::Left,
            KeyCode::Delete,
            KeyCode::Right,
            KeyCode::Backspace,
            KeyCode::Char('é'),
        ] {
            app.on_key(press(code));
            assert!(
                join_editor(&app)
                    .input
                    .is_char_boundary(join_editor(&app).cursor)
            );
        }

        let editor = join_editor(&app);
        assert_eq!(editor.input, "aéz");
        assert_eq!(editor.cursor, "aé".len());
        assert_eq!(editor.error, None);
        app.on_key(press(KeyCode::End));
        assert_eq!(join_editor(&app).cursor, "aéz".len());
    }

    #[test]
    fn typed_overlength_rejects_the_character_atomically_and_valid_edit_clears_error() {
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        open_join_editor(&mut app);
        app.on_event(Event::Paste("a".repeat(511))).unwrap();
        let before = join_editor(&app).input.clone();
        let cursor = join_editor(&app).cursor;

        app.on_key(press(KeyCode::Char('é')));

        assert_eq!(join_editor(&app).input, before);
        assert_eq!(join_editor(&app).cursor, cursor);
        assert_eq!(join_editor(&app).error, Some(CodeEditorError::TooLong));
        app.on_key(press(KeyCode::Backspace));
        assert_eq!(join_editor(&app).input.len(), 510);
        assert_eq!(join_editor(&app).error, None);
    }

    #[test]
    fn maximum_input_is_retained_when_the_next_insertion_is_rejected() {
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        open_join_editor(&mut app);
        app.on_event(Event::Paste("a".repeat(512))).unwrap();

        app.on_key(press(KeyCode::Char('b')));

        assert_eq!(join_editor(&app).input, "a".repeat(512));
        assert_eq!(join_editor(&app).cursor, 512);
        assert_eq!(join_editor(&app).error, Some(CodeEditorError::TooLong));
    }

    #[test]
    fn overlength_paste_is_all_or_nothing_and_a_valid_paste_clears_error() {
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        open_join_editor(&mut app);
        app.on_key(press(KeyCode::Char('é')));
        let before = join_editor(&app).input.clone();
        let cursor = join_editor(&app).cursor;

        app.on_event(Event::Paste("x".repeat(511))).unwrap();

        assert_eq!(join_editor(&app).input, before);
        assert_eq!(join_editor(&app).cursor, cursor);
        assert_eq!(join_editor(&app).error, Some(CodeEditorError::TooLong));
        app.on_event(Event::Paste("z".to_owned())).unwrap();
        assert_eq!(join_editor(&app).input, "éz");
        assert_eq!(join_editor(&app).error, None);
    }

    #[test]
    fn paste_outside_the_join_editor_is_ignored() {
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );

        let result = app.on_event(Event::Paste(VALID_URI.to_owned())).unwrap();

        assert_eq!(result, KeyResult::continue_without_action());
        assert!(app.link_modal.is_none());
        assert_eq!(fake.validations(), 0);
        assert!(fake.join_targets().is_empty());
    }

    #[test]
    fn focused_join_editor_inserts_global_shortcuts_instead_of_invoking_them() {
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        open_join_editor(&mut app);

        for character in ['q', 'l', 'j', 'm', ',', 'v', 'e', 's'] {
            let result = app.on_key(press(KeyCode::Char(character)));
            assert_eq!(result, KeyResult::continue_without_action());
        }

        assert_eq!(join_editor(&app).input, "qljm,ves");
        assert_eq!(app.view, View::Controls);
        assert_eq!(app.mode, VisualMode::Spectrum);
        assert_eq!(fake.activations(), 0);
        assert!(fake.mute_requests().is_empty());
    }

    #[test]
    fn escape_from_join_editor_has_no_clipboard_role_or_validation_side_effect() {
        let link = "resonance://join/full-private-test-link";
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok(link.to_owned())),
        );
        app.on_key(press(KeyCode::Char('l')));
        open_join_editor(&mut app);
        app.on_event(Event::Paste(VALID_URI.to_owned())).unwrap();

        let result = app.on_key(press(KeyCode::Esc));

        assert_eq!(result, KeyResult::continue_without_action());
        assert!(app.link_modal.is_none());
        assert_eq!(fake.validations(), 0);
        assert!(fake.join_targets().is_empty());
        assert_eq!(fake.activations(), 1);
    }

    #[test]
    fn enter_trims_only_outer_ascii_whitespace_before_returning_join_action() {
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        open_join_editor(&mut app);
        app.on_event(Event::Paste(format!(" \t{VALID_URI}\r\n")))
            .unwrap();

        let result = app.on_key(press(KeyCode::Enter));

        assert_eq!(result.action, Some(AppAction::Join(VALID_URI.to_owned())));
        assert!(matches!(app.link_modal, Some(LinkModal::CodeEditor(_))));
        assert_eq!(fake.validations(), 1);
        assert!(
            fake.join_targets().is_empty(),
            "key handling must not mutate role"
        );
    }

    #[test]
    fn empty_and_interior_whitespace_are_invalid_and_remain_editable() {
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        open_join_editor(&mut app);
        assert_eq!(app.on_key(press(KeyCode::Enter)).action, None);
        assert_eq!(join_editor(&app).error, Some(CodeEditorError::Invalid));

        app.on_event(Event::Paste(VALID_URI.to_owned())).unwrap();
        app.on_key(press(KeyCode::Home));
        for _ in 0..18 {
            app.on_key(press(KeyCode::Right));
        }
        app.on_key(press(KeyCode::Char(' ')));
        let exact = join_editor(&app).input.clone();
        let cursor = join_editor(&app).cursor;

        assert_eq!(app.on_key(press(KeyCode::Enter)).action, None);
        assert_eq!(join_editor(&app).input, exact);
        assert_eq!(join_editor(&app).cursor, cursor);
        assert_eq!(join_editor(&app).error, Some(CodeEditorError::Invalid));
        assert_eq!(fake.validations(), 2);
        assert!(fake.join_targets().is_empty());
    }

    #[test]
    fn connected_j_does_not_open_validate_or_join_and_explains_the_limit() {
        let (mut app, fake) = app_with_direct(
            DirectStatus::SecurelyConnected {
                desired_muted: false,
                peer_muted: false,
                interrupted: false,
                local_seat: DirectSeat::Zero,
                peer_seat: DirectSeat::One,
                peer_address: PEER_ADDRESS,
            },
            None,
        );

        let result = app.on_key(press(KeyCode::Char('j')));

        assert_eq!(result, KeyResult::continue_without_action());
        assert!(app.link_modal.is_none());
        assert_eq!(fake.validations(), 0);
        assert!(fake.join_targets().is_empty());
        assert_eq!(
            app.direct_view().unwrap().message,
            Some("Joining is unavailable while securely connected. Calls support 2 people.")
        );
    }

    #[test]
    fn activation_failure_remains_idle_and_visible() {
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Err(MintError::Activation(DirectError::Configuration))),
        );

        let result = app.on_key(press(KeyCode::Char('l')));

        assert_eq!(result.action, None);
        assert!(app.link_modal.is_none());
        let view = app.direct_view().unwrap();
        assert_eq!(view.state, ui::DirectState::Idle);
        assert_eq!(view.message, Some("Could not start direct-link listening."));
    }

    #[test]
    fn escape_dismisses_the_modal_and_requests_clipboard_cancellation() {
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok("resonance://join/link".to_string())),
        );
        app.on_key(press(KeyCode::Char('l')));

        let result = app.on_key(press(KeyCode::Esc));

        assert!(app.link_modal.is_none());
        assert_eq!(result.action, Some(AppAction::CancelClipboard));
    }

    #[test]
    fn modal_uses_the_live_asynchronous_clipboard_state() {
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok("resonance://join/link".to_string())),
        );
        app.on_key(press(KeyCode::Char('l')));

        assert!(matches!(
            app.link_modal(CopyState::Copying),
            Some(ui::LinkModalView::ReadOnly {
                copy: CopyState::Copying,
                ..
            })
        ));
        assert!(matches!(
            app.link_modal(CopyState::Copied),
            Some(ui::LinkModalView::ReadOnly {
                copy: CopyState::Copied,
                ..
            })
        ));
    }

    #[test]
    fn connected_l_is_disabled_with_the_two_person_limit() {
        let (mut app, fake) = app_with_direct(
            DirectStatus::SecurelyConnected {
                desired_muted: false,
                peer_muted: false,
                interrupted: false,
                local_seat: DirectSeat::Zero,
                peer_seat: DirectSeat::One,
                peer_address: PEER_ADDRESS,
            },
            None,
        );

        let result = app.on_key(press(KeyCode::Char('l')));

        assert_eq!(result.action, None);
        assert_eq!(fake.activations(), 0);
        assert_eq!(
            app.direct_view().unwrap().message,
            Some("A link is unavailable while securely connected. Calls support 2 people.")
        );
    }

    #[test]
    fn secure_participant_view_exposes_authenticated_address_mute_seats_and_direction() {
        let (app, _fake) = app_with_direct(
            DirectStatus::SecurelyConnected {
                desired_muted: true,
                peer_muted: true,
                interrupted: false,
                local_seat: DirectSeat::Zero,
                peer_seat: DirectSeat::One,
                peer_address: PEER_ADDRESS,
            },
            None,
        );

        assert_eq!(
            app.direct_view().unwrap(),
            ui::DirectView {
                state: ui::DirectState::SecurelyConnected,
                message: None,
                peer_muted: true,
                self_muted: true,
                own_seat: Some(0),
                peer_seat: Some(1),
                peer_address: Some(PEER_ADDRESS),
                direction: Some("0°"),
                accepts_reply: false,
            }
        );
    }

    #[test]
    fn every_recovery_status_maps_without_leaking_a_peer_address() {
        for (status, expected) in [
            (
                DirectStatus::Listening {
                    desired_muted: false,
                },
                ui::DirectState::Listening,
            ),
            (
                DirectStatus::Connecting {
                    desired_muted: false,
                },
                ui::DirectState::Connecting,
            ),
            (
                DirectStatus::Relistening {
                    desired_muted: false,
                },
                ui::DirectState::Relistening,
            ),
            (
                DirectStatus::Redialling {
                    desired_muted: false,
                },
                ui::DirectState::Redialling,
            ),
            (
                DirectStatus::Unreachable {
                    desired_muted: false,
                },
                ui::DirectState::Unreachable,
            ),
            (
                DirectStatus::Rejected {
                    desired_muted: false,
                },
                ui::DirectState::Rejected,
            ),
            (
                DirectStatus::TimedOut {
                    desired_muted: false,
                },
                ui::DirectState::TimedOut,
            ),
            (
                DirectStatus::RoomFull {
                    desired_muted: false,
                },
                ui::DirectState::RoomFull,
            ),
        ] {
            let (app, _fake) = app_with_direct(status, None);
            let view = app.direct_view().unwrap();
            assert_eq!(view.state, expected);
            assert_eq!(view.peer_address, None);
            assert_eq!(view.own_seat, None);
            assert_eq!(view.peer_seat, None);
        }
    }

    #[test]
    fn mute_toggles_worker_lifetime_desired_state_while_idle() {
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );

        app.on_key(press(KeyCode::Char('m')));
        app.on_key(press(KeyCode::Char('m')));

        assert_eq!(fake.mute_requests(), [true, false]);
        assert!(!app.direct_view().unwrap().self_muted);
    }

    fn worker_error() -> WorkerError {
        WorkerError {
            category: WorkerErrorCategory::Protocol,
            message: "private worker detail",
            errno: None,
        }
    }

    #[test]
    fn media_and_mute_errors_are_visible_and_secret_free() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        );
        fake.fail_push(worker_error());
        app.attach_direct(direct);

        push_mic(&mut mic, &[0.25]);
        app.frame(WIDTH);
        assert_eq!(
            app.direct_view().unwrap().message,
            Some("The direct media worker failed.")
        );

        fake.fail_mute(worker_error());
        app.on_key(press(KeyCode::Char('m')));
        app.frame(WIDTH);
        let view = app.direct_view().unwrap();
        assert_eq!(view.message, Some("Could not update microphone mute."));
        assert!(!view.self_muted, "a failed mute request must roll back");
        assert!(!format!("{view:?}").contains("private worker detail"));
    }

    #[test]
    fn frame_forwards_raw_capture_through_direct() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        );
        app.attach_direct(direct);
        let samples = bin_sine(21, WINDOW);

        push_mic(&mut mic, &samples);
        app.frame(WIDTH);

        assert_eq!(fake.pushed(), samples);
    }

    #[test]
    fn aec_forwards_processed_capture_through_direct() {
        let (mut mic, mut app) = mic_rig(4 * WINDOW);
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        );
        app.attach_direct(direct);
        enable_aec(&mut app);
        let tap = tap_visualiser(&mut app);
        let raw = bin_sine(21, 480);

        push_mic(&mut mic, &raw);
        app.frame(WIDTH);

        assert_eq!(fake.pushed(), tap.borrow().clone());
        assert_ne!(fake.pushed(), raw);
    }

    struct FakeClipboard {
        active: bool,
        cancel_result: Result<(), CopyFailure>,
        order: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    impl super::ClipboardPort for FakeClipboard {
        fn copy(
            &mut self,
            _link: String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + '_>> {
            Box::pin(async move {
                if self.active {
                    self.order.lock().unwrap().push("clipboard cancel/reap");
                }
                self.order.lock().unwrap().push("clipboard copy");
                self.active = true;
            })
        }

        fn cancel(
            &mut self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), CopyFailure>> + '_>>
        {
            Box::pin(async move {
                self.order.lock().unwrap().push("clipboard cancel/reap");
                self.active = false;
                self.cancel_result
            })
        }
    }

    #[tokio::test]
    async fn valid_join_validates_then_cancels_and_reaps_copy_before_worker_join() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok("resonance://join/old-minter-authority".to_owned())),
            order.clone(),
        );
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        let mut clipboard = FakeClipboard {
            active: false,
            cancel_result: Ok(()),
            order: order.clone(),
        };
        let copy = app.on_key(press(KeyCode::Char('l'))).action.unwrap();
        super::execute_action(copy, &mut app, &mut clipboard).await;
        order.lock().unwrap().clear();
        open_join_editor(&mut app);
        app.on_event(Event::Paste(VALID_URI.to_owned())).unwrap();

        let join = app.on_key(press(KeyCode::Enter)).action.unwrap();
        assert_eq!(*order.lock().unwrap(), ["validate"]);
        assert!(fake.join_targets().is_empty());
        super::execute_action(join, &mut app, &mut clipboard).await;

        assert_eq!(
            *order.lock().unwrap(),
            ["validate", "clipboard cancel/reap", "worker join"]
        );
        assert_eq!(fake.join_targets(), [VALID_URI]);
        assert!(app.link_modal.is_none());
        assert_eq!(
            app.direct_view().unwrap().state,
            ui::DirectState::Connecting
        );
    }

    #[tokio::test]
    async fn failed_clipboard_reap_keeps_join_editor_and_exact_minter_authority() {
        let old_link = "resonance://join/old-minter-authority";
        let order = Arc::new(Mutex::new(Vec::new()));
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok(old_link.to_owned())),
            order.clone(),
        );
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        app.on_key(press(KeyCode::Char('l')));
        open_join_editor(&mut app);
        app.on_event(Event::Paste(VALID_URI.to_owned())).unwrap();
        let action = app.on_key(press(KeyCode::Enter)).action.unwrap();
        let mut clipboard = FakeClipboard {
            active: true,
            cancel_result: Err(CopyFailure::Wait),
            order: order.clone(),
        };

        super::execute_action(action, &mut app, &mut clipboard).await;

        assert_eq!(
            *order.lock().unwrap(),
            ["validate", "clipboard cancel/reap"]
        );
        assert!(fake.join_targets().is_empty());
        assert!(matches!(
            app.link_modal(CopyState::Copied),
            Some(ui::LinkModalView::CodeEditor {
                input: VALID_URI,
                error: Some("Could not confirm clipboard cleanup."),
                ..
            })
        ));
        assert_eq!(app.on_key(press(KeyCode::Esc)).action, None);
        assert_eq!(
            app.on_key(press(KeyCode::Char('l'))).action,
            Some(AppAction::Copy(old_link.to_owned()))
        );
        assert_eq!(fake.activations(), 1);
    }

    #[tokio::test]
    async fn valid_join_activation_failure_is_destructive_dismisses_and_reports() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok("resonance://join/old-minter-authority".to_owned())),
            order.clone(),
        );
        fake.set_join_results([Err(SessionJoinError::Activation(JoinError::Setup))]);
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        app.on_key(press(KeyCode::Char('l')));
        open_join_editor(&mut app);
        app.on_event(Event::Paste(VALID_URI.to_owned())).unwrap();
        let action = app.on_key(press(KeyCode::Enter)).action.unwrap();
        let mut clipboard = FakeClipboard {
            active: true,
            cancel_result: Ok(()),
            order,
        };

        super::execute_action(action, &mut app, &mut clipboard).await;

        assert!(app.link_modal.is_none());
        let view = app.direct_view().unwrap();
        assert_eq!(view.state, ui::DirectState::Idle);
        assert_eq!(view.message, Some("Could not join the direct link."));
        assert_eq!(fake.join_targets(), [VALID_URI]);
    }

    struct ConnectOnCancelClipboard {
        direct: FakeDirectControl,
        order: Arc<Mutex<Vec<&'static str>>>,
    }

    impl super::ClipboardPort for ConnectOnCancelClipboard {
        fn copy(
            &mut self,
            _link: String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + '_>> {
            Box::pin(async {})
        }

        fn cancel(
            &mut self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), CopyFailure>> + '_>>
        {
            Box::pin(async move {
                self.order.lock().unwrap().push("clipboard cancel/reap");
                self.direct.set_status(DirectStatus::SecurelyConnected {
                    desired_muted: false,
                    peer_muted: false,
                    interrupted: false,
                    local_seat: DirectSeat::Zero,
                    peer_seat: DirectSeat::One,
                    peer_address: PEER_ADDRESS,
                });
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn readiness_during_clipboard_await_preserves_minter_and_reports_disablement() {
        let old_link = "resonance://join/old-minter-authority";
        let order = Arc::new(Mutex::new(Vec::new()));
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok(old_link.to_owned())),
            order.clone(),
        );
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        app.on_key(press(KeyCode::Char('l')));
        order.lock().unwrap().clear();
        open_join_editor(&mut app);
        app.on_event(Event::Paste(VALID_URI.to_owned())).unwrap();
        let action = app.on_key(press(KeyCode::Enter)).action.unwrap();
        let mut clipboard = ConnectOnCancelClipboard {
            direct: fake.clone(),
            order: order.clone(),
        };

        super::execute_action(action, &mut app, &mut clipboard).await;

        assert_eq!(
            *order.lock().unwrap(),
            ["validate", "clipboard cancel/reap"]
        );
        assert!(fake.join_targets().is_empty());
        assert!(app.link_modal.is_none());
        assert_eq!(
            app.direct_view().unwrap().message,
            Some("Joining is unavailable while securely connected. Calls support 2 people.")
        );

        fake.set_status(DirectStatus::Listening {
            desired_muted: false,
        });
        app.refresh_direct(Instant::now());
        let repeated = app.on_key(press(KeyCode::Char('l')));
        assert_eq!(repeated.action, Some(AppAction::Copy(old_link.to_owned())));
        assert_eq!(fake.activations(), 1);
    }

    #[tokio::test]
    async fn finish_reports_clipboard_cleanup_before_shutdown_and_still_shuts_down() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
            order.clone(),
        );
        fake.fail_shutdown(worker_error());
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        let mut clipboard = FakeClipboard {
            active: true,
            cancel_result: Err(CopyFailure::Wait),
            order: order.clone(),
        };

        let error = super::finish(Ok(()), &mut app, &mut clipboard)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Could not confirm clipboard cleanup: Could not wait for clipboard copy."
        );
        assert_eq!(
            *order.lock().unwrap(),
            ["clipboard cancel/reap", "direct shutdown"]
        );
    }

    #[tokio::test]
    async fn shutdown_error_is_reported_only_without_a_prior_app_error() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
            order.clone(),
        );
        fake.fail_shutdown(worker_error());
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        let mut clipboard = FakeClipboard {
            active: false,
            cancel_result: Ok(()),
            order: order.clone(),
        };

        let error = super::finish(Ok(()), &mut app, &mut clipboard)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Could not shut down the direct session")
        );

        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
            order.clone(),
        );
        fake.fail_shutdown(worker_error());
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        clipboard.cancel_result = Err(CopyFailure::Wait);
        order.lock().unwrap().clear();
        let prior = anyhow::anyhow!("prior app error");
        let error = super::finish(Err(prior), &mut app, &mut clipboard)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "prior app error");
        assert_eq!(
            *order.lock().unwrap(),
            ["clipboard cancel/reap", "direct shutdown"]
        );
    }

    #[tokio::test]
    async fn relistening_l_recopies_cached_link_after_cancelling_and_reaping_prior_copy() {
        let link = "resonance://join/stable-private-link";
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (direct, fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok(link.to_owned())),
            order.clone(),
        );
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        let mut clipboard = FakeClipboard {
            active: false,
            cancel_result: Ok(()),
            order: order.clone(),
        };
        let first = app.on_key(press(KeyCode::Char('l'))).action.unwrap();
        super::execute_action(first, &mut app, &mut clipboard).await;
        fake.set_status(DirectStatus::SecurelyConnected {
            desired_muted: false,
            peer_muted: false,
            interrupted: false,
            local_seat: DirectSeat::Zero,
            peer_seat: DirectSeat::One,
            peer_address: PEER_ADDRESS,
        });
        app.refresh_direct(Instant::now());
        fake.set_status(DirectStatus::Relistening {
            desired_muted: false,
        });
        app.refresh_direct(Instant::now());

        let repeated = app.on_key(press(KeyCode::Char('l'))).action.unwrap();
        assert_eq!(repeated, AppAction::Copy(link.to_owned()));
        super::execute_action(repeated, &mut app, &mut clipboard).await;

        assert_eq!(
            *order.lock().unwrap(),
            ["clipboard copy", "clipboard cancel/reap", "clipboard copy"]
        );
        assert_eq!(fake.activations(), 1);
    }

    #[tokio::test]
    async fn repeated_copy_reaps_first_and_exit_cancels_before_direct_shutdown() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (direct, _fake) = fake_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok("resonance://join/link".to_string())),
            order.clone(),
        );
        let (_mic, mut app) = mic_rig(WINDOW);
        app.attach_direct(direct);
        let mut clipboard = FakeClipboard {
            active: false,
            cancel_result: Ok(()),
            order: order.clone(),
        };

        let first = app.on_key(press(KeyCode::Char('l'))).action.unwrap();
        super::execute_action(first, &mut app, &mut clipboard).await;
        let repeated = app.on_key(press(KeyCode::Char('l'))).action.unwrap();
        super::execute_action(repeated, &mut app, &mut clipboard).await;
        super::finish(Ok(()), &mut app, &mut clipboard)
            .await
            .unwrap();

        assert_eq!(
            *order.lock().unwrap(),
            [
                "clipboard copy",
                "clipboard cancel/reap",
                "clipboard copy",
                "clipboard cancel/reap",
                "direct shutdown",
            ]
        );
    }

    #[derive(Clone, Default)]
    struct SharedLog(Arc<Mutex<(Vec<u8>, usize, usize)>>);

    impl SharedLog {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().0.clone()).unwrap()
        }

        fn flushes(&self) -> usize {
            self.0.lock().unwrap().1
        }

        fn flushed_text(&self) -> String {
            let state = self.0.lock().unwrap();
            String::from_utf8(state.0[..state.2].to_vec()).unwrap()
        }
    }

    impl Write for SharedLog {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut state = self.0.lock().unwrap();
            state.1 += 1;
            state.2 = state.0.len();
            Ok(())
        }
    }

    struct FailingLog;

    impl Write for FailingLog {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("injected session log failure"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("injected session log failure"))
        }
    }

    fn attach_shared_log(app: &mut App, start: Instant) -> SharedLog {
        let log = SharedLog::default();
        app.attach_session_log(start, Ok(EventWriter::new(start, Box::new(log.clone()))));
        log
    }

    fn secure(peer_muted: bool) -> DirectStatus {
        DirectStatus::SecurelyConnected {
            desired_muted: false,
            peer_muted,
            interrupted: false,
            local_seat: DirectSeat::One,
            peer_seat: DirectSeat::Zero,
            peer_address: PEER_ADDRESS,
        }
    }

    #[tokio::test]
    async fn session_log_records_status_transitions_lifecycle_stats_and_final_flush() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        let log = attach_shared_log(&mut app, start);

        app.refresh_direct(at(10));
        fake.set_status(DirectStatus::Connecting {
            desired_muted: false,
        });
        app.refresh_direct(at(20));
        fake.set_status(DirectStatus::Connecting {
            desired_muted: true,
        });
        app.refresh_direct(at(30));
        fake.set_status(secure(false));
        fake.publish(ready(3, false));
        app.refresh_direct(at(40));
        fake.set_status(secure(true));
        fake.publish(WorkerEvent::PeerMuted {
            attempt_id: 3,
            muted: true,
        });
        app.refresh_direct(at(50));
        fake.set_counters(DirectCounters {
            underruns: 1,
            outbound_overflows: 2,
            playout_overflows: 3,
            receive_errors: 4,
            send_failures: 5,
        });
        app.refresh_direct(at(1000));
        app.refresh_direct(at(1500));
        fake.set_status(DirectStatus::Relistening {
            desired_muted: false,
        });
        fake.publish(WorkerEvent::Closed { attempt_id: 3 });
        app.refresh_direct(at(1600));

        assert_eq!(
            log.text(),
            "{\"event\":\"status\",\"t\":10,\"status\":\"idle\"}\n\
             {\"event\":\"status\",\"t\":20,\"status\":\"connecting\"}\n\
             {\"event\":\"status\",\"t\":40,\"status\":\"securely_connected\"}\n\
             {\"event\":\"seat_assigned\",\"t\":40,\"seat\":1}\n\
             {\"event\":\"peer_connected\",\"t\":40}\n\
             {\"event\":\"peer_muted\",\"t\":50,\"muted\":true}\n\
             {\"event\":\"stats\",\"t\":1000,\"underruns\":1,\"outbound_overflows\":2,\
             \"playout_overflows\":3,\"malformed\":0,\"stale\":0,\"receive_errors\":4,\"send_failures\":5}\n\
             {\"event\":\"status\",\"t\":1600,\"status\":\"relistening\"}\n\
             {\"event\":\"peer_lost\",\"t\":1600}\n"
        );
        assert_eq!(log.flushes(), 6);

        let mut clipboard = FakeClipboard {
            active: false,
            cancel_result: Ok(()),
            order: Arc::new(Mutex::new(Vec::new())),
        };
        super::finish(Ok(()), &mut app, &mut clipboard)
            .await
            .unwrap();
        assert_eq!(log.flushes(), 7);
    }

    fn ready(attempt_id: u64, peer_muted: bool) -> WorkerEvent {
        WorkerEvent::SecureReady {
            attempt_id,
            local_seat: 1,
            peer_seat: 0,
            peer_muted,
        }
    }

    fn event_names(log: &SharedLog) -> Vec<String> {
        log.text()
            .lines()
            .map(|line| line.split('"').nth(3).unwrap().to_owned())
            .collect()
    }

    #[test]
    fn session_log_writes_readiness_and_closure_from_one_drained_batch() {
        let start = Instant::now();
        let (mut app, fake) = app_with_direct(
            DirectStatus::Listening {
                desired_muted: false,
            },
            None,
        );
        let log = attach_shared_log(&mut app, start);
        app.refresh_direct(start);

        fake.set_status(DirectStatus::Relistening {
            desired_muted: false,
        });
        fake.publish(ready(5, true));
        fake.publish(WorkerEvent::Closed { attempt_id: 5 });
        app.refresh_direct(start + Duration::from_millis(20));

        assert_eq!(
            log.text(),
            "{\"event\":\"status\",\"t\":0,\"status\":\"listening\"}\n\
             {\"event\":\"status\",\"t\":20,\"status\":\"relistening\"}\n\
             {\"event\":\"seat_assigned\",\"t\":20,\"seat\":1}\n\
             {\"event\":\"peer_connected\",\"t\":20}\n\
             {\"event\":\"peer_muted\",\"t\":20,\"muted\":true}\n\
             {\"event\":\"peer_lost\",\"t\":20}\n"
        );
    }

    #[test]
    fn session_log_closes_an_unclosed_attempt_before_the_next_readiness() {
        let start = Instant::now();
        let (mut app, fake) = app_with_direct(
            DirectStatus::Connecting {
                desired_muted: false,
            },
            None,
        );
        let log = attach_shared_log(&mut app, start);

        fake.publish(ready(1, false));
        app.refresh_direct(start);
        fake.publish(WorkerEvent::Waiting { attempt_id: 2 });
        fake.publish(WorkerEvent::PeerMuted {
            attempt_id: 1,
            muted: true,
        });
        app.refresh_direct(start);
        fake.publish(ready(3, false));
        fake.publish(WorkerEvent::Failed {
            attempt_id: 3,
            error: worker_error(),
        });
        app.refresh_direct(start);

        assert_eq!(
            event_names(&log),
            [
                "status",
                "seat_assigned",
                "peer_connected",
                "peer_lost",
                "seat_assigned",
                "peer_connected",
                "peer_lost",
            ]
        );
    }

    #[test]
    fn session_log_derives_lifecycle_from_worker_events_not_status_snapshots() {
        let start = Instant::now();
        let (mut app, fake) = app_with_direct(
            DirectStatus::Connecting {
                desired_muted: false,
            },
            None,
        );
        let log = attach_shared_log(&mut app, start);

        fake.set_status(secure(true));
        app.refresh_direct(start);
        fake.set_status(DirectStatus::Redialling {
            desired_muted: false,
        });
        app.refresh_direct(start);

        assert_eq!(event_names(&log), ["status", "status"]);
    }

    #[tokio::test]
    async fn finish_writes_final_worker_diagnostics_before_the_final_flush() {
        for shutdown_error in [None, Some(worker_error())] {
            let start = Instant::now();
            let (mut app, fake) = app_with_direct(
                DirectStatus::Idle {
                    desired_muted: false,
                },
                None,
            );
            let log = attach_shared_log(&mut app, start);
            if let Some(error) = shutdown_error {
                fake.fail_shutdown(error);
            }
            fake.finish_with(Diagnostic::WorkerExit(WorkerExit::Shutdown));
            let mut clipboard = FakeClipboard {
                active: false,
                cancel_result: Ok(()),
                order: Arc::new(Mutex::new(Vec::new())),
            };

            let result = super::finish(Ok(()), &mut app, &mut clipboard).await;

            assert_eq!(result.is_err(), shutdown_error.is_some());
            let flushed = log.flushed_text();
            assert_eq!(flushed, log.text(), "final diagnostics were not flushed");
            assert!(
                flushed
                    .lines()
                    .last()
                    .is_some_and(|line| line.starts_with("{\"event\":\"worker_exit\",")),
                "{flushed}"
            );
        }
    }

    #[test]
    fn session_log_records_each_newly_minted_link_once() {
        let start = Instant::now();
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok("resonance://join/full-private-test-link".to_owned())),
        );
        let log = attach_shared_log(&mut app, start);
        app.refresh_direct(start);

        app.on_key(press(KeyCode::Char('l')));
        app.on_key(press(KeyCode::Char('l')));
        app.refresh_direct(start);

        let text = log.text();
        let names: Vec<&str> = text
            .lines()
            .map(|line| line.split('"').nth(3).unwrap())
            .collect();
        assert_eq!(names, ["status", "link_minted", "status"]);
        assert!(log.text().ends_with("\"status\":\"listening\"}\n"));
        assert!(!log.text().contains("resonance://"));
    }

    #[test]
    fn session_log_writes_drained_diagnostics_before_link_minted_and_status_lines() {
        let start = Instant::now();
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            Some(Ok("resonance://join/full-private-test-link".to_owned())),
        );
        let log = attach_shared_log(&mut app, start);

        fake.push_diagnostic(Diagnostic::Addresses(vec![std::net::Ipv4Addr::LOCALHOST]));
        app.on_key(press(KeyCode::Char('l')));
        fake.push_diagnostic(Diagnostic::BootstrapResult(BootstrapResult::Unreachable));
        app.refresh_direct(start);

        let text = log.text();
        let names: Vec<&str> = text
            .lines()
            .map(|line| line.split('"').nth(3).unwrap())
            .collect();
        assert_eq!(
            names,
            ["addresses", "link_minted", "bootstrap_result", "status"]
        );
    }

    #[test]
    fn session_log_write_failure_shows_one_message_and_the_app_keeps_running() {
        let start = Instant::now();
        let (mut app, fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        app.attach_session_log(start, Ok(EventWriter::new(start, Box::new(FailingLog))));

        app.frame(WIDTH);
        assert_eq!(
            app.direct_view().unwrap().message,
            Some(super::SESSION_LOG_FAILED)
        );
        assert!(app.session_log.is_none());

        fake.set_status(DirectStatus::Listening {
            desired_muted: false,
        });
        app.frame(WIDTH);
        app.frame(WIDTH);
        let view = app.direct_view().unwrap();
        assert_eq!(view.state, ui::DirectState::Listening);
        assert_eq!(view.message, Some(super::SESSION_LOG_FAILED));
    }

    #[test]
    fn session_log_writes_one_stats_line_after_a_multi_second_gap() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );
        let log = attach_shared_log(&mut app, start);

        app.refresh_direct(at(3500));
        app.refresh_direct(at(3600));
        app.refresh_direct(at(3700));
        app.refresh_direct(at(4100));

        let text = log.text();
        let stats: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("{\"event\":\"stats\""))
            .map(|line| line.split(',').nth(1).unwrap())
            .collect();
        assert_eq!(stats, ["\"t\":3500", "\"t\":4100"]);
    }

    #[test]
    fn session_log_creation_failure_is_shown_in_the_tui() {
        let (mut app, _fake) = app_with_direct(
            DirectStatus::Idle {
                desired_muted: false,
            },
            None,
        );

        app.attach_session_log(
            Instant::now(),
            Err(io::Error::other("injected creation failure")),
        );
        app.frame(WIDTH);

        assert_eq!(
            app.direct_view().unwrap().message,
            Some(super::SESSION_LOG_FAILED)
        );
        assert!(app.session_log.is_none());
    }

    #[derive(Clone)]
    struct RecordingWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn recording_writer() -> (RecordingWriter, Arc<Mutex<Vec<u8>>>) {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        (RecordingWriter(bytes.clone()), bytes)
    }

    struct FailFirstFlushWriter(Arc<Mutex<(Vec<u8>, usize)>>);

    impl Write for FailFirstFlushWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut state = self.0.lock().unwrap();
            state.1 += 1;
            if state.1 == 1 {
                Err(io::Error::other("enable flush failed"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn bracketed_paste_enable_failure_still_writes_disable_and_preserves_error() {
        let state = Arc::new(Mutex::new((Vec::new(), 0)));
        let error = match BracketedPasteGuard::new(FailFirstFlushWriter(state.clone())) {
            Ok(_) => panic!("first flush must fail"),
            Err(error) => error,
        };

        assert_eq!(error.to_string(), "enable flush failed");
        assert_eq!(state.lock().unwrap().0, b"\x1b[?2004h\x1b[?2004l");
    }

    #[test]
    fn bracketed_paste_guard_enables_before_disabling_on_normal_return() {
        let (writer, bytes) = recording_writer();
        {
            let _guard = BracketedPasteGuard::new(writer).unwrap();
            assert_eq!(*bytes.lock().unwrap(), b"\x1b[?2004h");
        }

        assert_eq!(*bytes.lock().unwrap(), b"\x1b[?2004h\x1b[?2004l");
    }

    #[test]
    fn bracketed_paste_guard_disables_after_app_or_event_error_return() {
        fn fail(writer: RecordingWriter) -> io::Result<()> {
            let _guard = BracketedPasteGuard::new(writer)?;
            Err(io::Error::other("event failed"))
        }

        let (writer, bytes) = recording_writer();
        assert!(fail(writer).is_err());

        assert_eq!(*bytes.lock().unwrap(), b"\x1b[?2004h\x1b[?2004l");
    }

    #[test]
    fn bracketed_paste_guard_disables_during_external_panic_unwind() {
        let (writer, bytes) = recording_writer();
        let panic = catch_unwind(AssertUnwindSafe(|| {
            let _guard = BracketedPasteGuard::new(writer).unwrap();
            panic!("event panic");
        }));

        assert!(panic.is_err());
        assert_eq!(*bytes.lock().unwrap(), b"\x1b[?2004h\x1b[?2004l");
    }

    fn reply(code: &str) -> PendingReply {
        PendingReply {
            code: code.to_owned(),
            expires: Instant::now() + Duration::from_secs(600),
            strict_router: false,
            reason: ReplyReason::NoDirectRoute,
        }
    }

    fn listening() -> DirectStatus {
        DirectStatus::Listening {
            desired_muted: false,
        }
    }

    fn awaiting_paste() -> DirectStatus {
        DirectStatus::AwaitingPaste {
            desired_muted: false,
        }
    }

    fn reconnecting(local_seat: DirectSeat) -> DirectStatus {
        let peer_seat = match local_seat {
            DirectSeat::Zero => DirectSeat::One,
            DirectSeat::One => DirectSeat::Zero,
        };
        DirectStatus::SecurelyConnected {
            desired_muted: false,
            peer_muted: false,
            interrupted: true,
            local_seat,
            peer_seat,
            peer_address: PEER_ADDRESS,
        }
    }

    #[test]
    fn a_link_that_takes_time_opens_and_copies_when_it_is_ready() {
        let idle = DirectStatus::Idle {
            desired_muted: false,
        };
        let (mut app, fake) = app_with_direct(idle, None);
        fake.0.lock().unwrap().hold_mint = true;

        let pressed = app.on_key(press(KeyCode::Char('l')));
        assert_eq!(pressed, KeyResult::continue_without_action());
        assert!(matches!(app.link_modal, Some(LinkModal::PreparingLink)));
        assert_eq!(app.refresh_direct(Instant::now()), None);
        assert!(matches!(app.link_modal, Some(LinkModal::PreparingLink)));

        fake.0.lock().unwrap().cached_link = Some("the link".to_owned());
        fake.set_status(listening());
        assert_eq!(
            app.refresh_direct(Instant::now()),
            Some(AppAction::Copy("the link".to_owned()))
        );
        assert!(matches!(&app.link_modal, Some(LinkModal::ReadOnly(link)) if link == "the link"));
        assert_eq!(app.refresh_direct(Instant::now()), None, "copied once");
    }

    #[test]
    fn a_link_that_fails_later_closes_its_window_and_says_so() {
        let idle = DirectStatus::Idle {
            desired_muted: false,
        };
        let (mut app, fake) = app_with_direct(idle, None);
        fake.0.lock().unwrap().hold_mint = true;
        app.on_key(press(KeyCode::Char('l')));

        fake.set_status(idle);
        fake.0.lock().unwrap().notice = Some(Notice::LinkFailed);
        app.refresh_direct(Instant::now());

        assert!(app.link_modal.is_none());
        assert_eq!(
            app.direct_view().unwrap().message,
            Some("Could not start direct-link listening.")
        );
    }

    #[test]
    fn a_reply_code_opens_copies_updates_and_closes_with_the_session() {
        let (mut app, fake) = app_with_direct(awaiting_paste(), None);
        fake.0.lock().unwrap().reply = Some(reply("first"));

        assert_eq!(
            app.refresh_direct(Instant::now()),
            Some(AppAction::Copy("first".to_owned()))
        );
        assert_eq!(app.refresh_direct(Instant::now()), None);
        assert_eq!(
            app.on_key(press(KeyCode::Char('c'))).action,
            Some(AppAction::Copy("first".to_owned()))
        );

        {
            let mut state = fake.0.lock().unwrap();
            state.reply = Some(PendingReply {
                reason: ReplyReason::NetworkChanged,
                ..reply("second")
            });
        }
        assert_eq!(
            app.refresh_direct(Instant::now()),
            Some(AppAction::Copy("second".to_owned()))
        );
        assert!(matches!(
            app.link_modal(CopyState::Copied),
            Some(ui::LinkModalView::Reply { intro, .. }) if intro.starts_with("Your network changed.")
        ));

        fake.0.lock().unwrap().reply = None;
        fake.set_status(secure(false));
        assert_eq!(app.refresh_direct(Instant::now()), None);
        assert!(app.link_modal.is_none(), "connecting closes the window");
    }

    #[test]
    fn escape_in_the_reply_window_cancels_joining() {
        let (mut app, fake) = app_with_direct(awaiting_paste(), None);
        fake.0.lock().unwrap().reply = Some(reply("code"));
        app.refresh_direct(Instant::now());

        let result = app.on_key(press(KeyCode::Esc));

        assert_eq!(result.action, Some(AppAction::CancelClipboard));
        assert_eq!(fake.0.lock().unwrap().cancelled, 1);
        assert!(app.link_modal.is_none());
        assert_eq!(app.refresh_direct(Instant::now()), None);
        assert!(app.link_modal.is_none());
    }

    #[test]
    fn a_reply_code_never_replaces_text_being_typed() {
        let (mut app, fake) = app_with_direct(awaiting_paste(), None);
        app.on_key(press(KeyCode::Char('j')));
        app.on_event(Event::Paste("half a link".to_owned()));
        fake.0.lock().unwrap().reply = Some(reply("code"));

        assert_eq!(app.refresh_direct(Instant::now()), None);
        assert_eq!(join_editor(&app).input, "half a link");
        app.on_key(press(KeyCode::Esc));
        assert!(app.refresh_direct(Instant::now()).is_some());
    }

    #[test]
    fn pasting_a_reply_code_connects_and_a_refusal_explains_itself() {
        let (mut app, fake) = app_with_direct(listening(), None);
        app.on_key(press(KeyCode::Char('r')));
        app.on_event(Event::Paste(" the code\n".to_owned()));
        fake.0.lock().unwrap().paste_result = Err(ReplyError::Invalid);

        app.on_key(press(KeyCode::Enter));
        assert_eq!(
            join_editor(&app).error.unwrap().message(),
            "That code is not for this link."
        );

        fake.0.lock().unwrap().paste_result = Ok(());
        app.on_key(press(KeyCode::Enter));
        assert!(app.link_modal.is_none());
        assert_eq!(fake.0.lock().unwrap().pasted, ["the code", "the code"]);
        assert_eq!(fake.validations(), 0, "a reply code is not a link");
    }

    #[test]
    fn reply_codes_can_be_pasted_only_by_a_waiting_or_interrupted_host() {
        let disconnected = DirectStatus::Unreachable {
            desired_muted: false,
        };
        for (status, allowed) in [
            (listening(), true),
            (reconnecting(DirectSeat::Zero), true),
            (reconnecting(DirectSeat::One), false),
            (secure(false), false),
            (awaiting_paste(), false),
            (disconnected, false),
        ] {
            let (mut app, _) = app_with_direct(status, None);
            assert_eq!(app.direct_view().unwrap().accepts_reply, allowed);
            app.on_key(press(KeyCode::Char('r')));
            assert_eq!(app.link_modal.is_some(), allowed, "{status:?}");
        }
    }

    #[test]
    fn an_interrupted_call_shows_reconnecting_and_keeps_the_peer_visible() {
        let (app, _) = app_with_direct(reconnecting(DirectSeat::One), None);

        let view = app.direct_view().unwrap();

        assert_eq!(view.state, ui::DirectState::Reconnecting);
        assert_eq!(view.peer_address, Some(PEER_ADDRESS));
    }

    #[test]
    fn remaining_minutes_round_up_and_stop_at_zero() {
        let now = Instant::now();
        for (secs, minutes) in [(600, 10), (541, 10), (540, 9), (1, 1), (0, 0)] {
            assert_eq!(
                super::minutes_until(now + Duration::from_secs(secs), now),
                minutes
            );
        }
        assert_eq!(super::minutes_until(now, now + Duration::from_secs(5)), 0);
    }
}
