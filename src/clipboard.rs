use std::ffi::OsString;
use std::fmt;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
#[cfg(test)]
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const COPY_DEADLINE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CopyFailure {
    Spawn,
    Write,
    Exit,
    Wait,
    Timeout,
    Cancelled,
}

impl CopyFailure {
    fn message(self) -> &'static str {
        match self {
            Self::Spawn => "Could not start clipboard copy.",
            Self::Write => "Could not write to the clipboard.",
            Self::Exit => "Clipboard copy failed.",
            Self::Wait => "Could not wait for clipboard copy.",
            Self::Timeout => "Clipboard copy timed out.",
            Self::Cancelled => "Clipboard copy was cancelled.",
        }
    }
}

impl fmt::Display for CopyFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for CopyFailure {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CopyState {
    Copying,
    Copied,
    Failed(CopyFailure),
}

#[derive(Clone)]
struct Config {
    executable: OsString,
    args: Vec<OsString>,
    deadline: Duration,
    #[cfg(test)]
    fail_final_wait: bool,
    #[cfg(test)]
    cleanup_gate: Option<CleanupGate>,
}

#[cfg(test)]
#[derive(Clone)]
struct CleanupGate {
    reached: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

#[cfg(test)]
impl CleanupGate {
    fn new() -> Self {
        Self {
            reached: Arc::new(Semaphore::new(0)),
            release: Arc::new(Semaphore::new(0)),
        }
    }

    async fn pause(&self) {
        self.reached.add_permits(1);
        self.release.acquire().await.unwrap().forget();
    }

    async fn wait_until_reached(&self) {
        self.reached.acquire().await.unwrap().forget();
    }

    fn release(&self) {
        self.release.add_permits(1);
    }
}

struct PublishedState {
    generation: u64,
    copy: CopyState,
    spawn_blocked: bool,
}

#[derive(Clone, Copy)]
struct JobCompletion {
    copy: CopyState,
    reap_confirmed: bool,
}

impl JobCompletion {
    fn finished(copy: CopyState) -> Self {
        Self {
            copy,
            reap_confirmed: true,
        }
    }

    fn after_cleanup(failure: CopyFailure, reap_confirmed: bool) -> Self {
        Self {
            copy: CopyState::Failed(if reap_confirmed {
                failure
            } else {
                CopyFailure::Wait
            }),
            reap_confirmed,
        }
    }
}

struct Job {
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<JobCompletion>,
}

pub(crate) struct Clipboard {
    state: Arc<Mutex<PublishedState>>,
    generation: u64,
    job: Option<Job>,
    config: Config,
}

impl Clipboard {
    pub(crate) fn new() -> Self {
        Self::with_config(OsString::from("pbcopy"), Vec::new(), COPY_DEADLINE)
    }

    fn with_config(executable: OsString, args: Vec<OsString>, deadline: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(PublishedState {
                generation: 0,
                copy: CopyState::Failed(CopyFailure::Spawn),
                spawn_blocked: false,
            })),
            generation: 0,
            job: None,
            config: Config {
                executable,
                args,
                deadline,
                #[cfg(test)]
                fail_final_wait: false,
                #[cfg(test)]
                cleanup_gate: None,
            },
        }
    }

    #[cfg(test)]
    fn with_test_config(
        executable: impl Into<OsString>,
        args: Vec<OsString>,
        deadline: Duration,
    ) -> Self {
        Self::with_config(executable.into(), args, deadline)
    }

    #[cfg(test)]
    fn with_test_final_wait_failure(
        executable: impl Into<OsString>,
        args: Vec<OsString>,
        deadline: Duration,
    ) -> Self {
        let mut clipboard = Self::with_test_config(executable, args, deadline);
        clipboard.config.fail_final_wait = true;
        clipboard
    }

    #[cfg(test)]
    fn with_test_cleanup_gate(
        executable: impl Into<OsString>,
        args: Vec<OsString>,
        deadline: Duration,
    ) -> (Self, CleanupGate) {
        let mut clipboard = Self::with_test_config(executable, args, deadline);
        let gate = CleanupGate::new();
        clipboard.config.cleanup_gate = Some(gate.clone());
        (clipboard, gate)
    }

    pub(crate) async fn copy(&mut self, link: &str) {
        let _ = self.stop_job().await;
        if self.state.lock().unwrap().spawn_blocked {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.publish(self.generation, CopyState::Copying);

        let generation = self.generation;
        let config = self.config.clone();
        let link = link.as_bytes().to_vec();
        let state = Arc::clone(&self.state);
        let (cancel, cancelled) = oneshot::channel();
        let task = tokio::spawn(async move {
            let completion = run_copy(config, link, cancelled).await;
            let mut published = state.lock().unwrap();
            if !completion.reap_confirmed {
                published.spawn_blocked = true;
            }
            if published.generation == generation {
                published.copy = completion.copy;
            }
            completion
        });
        self.job = Some(Job {
            cancel: Some(cancel),
            task,
        });
    }

    pub(crate) async fn cancel(&mut self) -> Result<(), CopyFailure> {
        self.stop_job().await
    }

    pub(crate) fn state(&self) -> CopyState {
        self.state.lock().unwrap().copy
    }

    fn publish(&self, generation: u64, copy: CopyState) {
        let mut state = self.state.lock().unwrap();
        state.generation = generation;
        state.copy = copy;
    }

    fn block_spawning(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        state.spawn_blocked = true;
        if state.generation == generation {
            state.copy = CopyState::Failed(CopyFailure::Wait);
        }
    }

    async fn stop_job(&mut self) -> Result<(), CopyFailure> {
        let generation = self.generation;
        let completion = {
            let Some(job) = self.job.as_mut() else {
                return if self.state.lock().unwrap().spawn_blocked {
                    Err(CopyFailure::Wait)
                } else {
                    Ok(())
                };
            };
            if let Some(cancel) = job.cancel.take() {
                let _ = cancel.send(());
            }
            (&mut job.task).await
        };
        self.job = None;
        match completion {
            Ok(completion) if completion.reap_confirmed => Ok(()),
            Ok(_) | Err(_) => {
                self.block_spawning(generation);
                Err(CopyFailure::Wait)
            }
        }
    }
}

impl fmt::Debug for Clipboard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Clipboard")
            .field("state", &self.state())
            .field("active", &self.job.is_some())
            .finish()
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        if let Some(mut job) = self.job.take() {
            if let Some(cancel) = job.cancel.take() {
                let _ = cancel.send(());
            }
            job.task.abort();
        }
    }
}

async fn run_copy(
    config: Config,
    link: Vec<u8>,
    cancelled: oneshot::Receiver<()>,
) -> JobCompletion {
    let mut command = Command::new(&config.executable);
    command
        .args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            return JobCompletion::finished(CopyState::Failed(CopyFailure::Spawn));
        }
    };

    let completed = tokio::select! {
        _ = cancelled => None,
        completed = timeout(config.deadline, write_and_wait(&mut child, &link)) => Some(completed),
    };
    match completed {
        None => cleanup_completion(&config, &mut child, CopyFailure::Cancelled).await,
        Some(Err(_)) => cleanup_completion(&config, &mut child, CopyFailure::Timeout).await,
        Some(Ok(Ok(()))) => JobCompletion::finished(CopyState::Copied),
        Some(Ok(Err(failure))) => {
            if matches!(failure, CopyFailure::Write | CopyFailure::Wait) {
                cleanup_completion(&config, &mut child, failure).await
            } else {
                JobCompletion::finished(CopyState::Failed(failure))
            }
        }
    }
}

async fn write_and_wait(child: &mut Child, link: &[u8]) -> Result<(), CopyFailure> {
    let mut stdin = child.stdin.take().ok_or(CopyFailure::Write)?;
    stdin
        .write_all(link)
        .await
        .map_err(|_| CopyFailure::Write)?;
    drop(stdin);
    let status = child.wait().await.map_err(|_| CopyFailure::Wait)?;
    if status.success() {
        Ok(())
    } else {
        Err(CopyFailure::Exit)
    }
}

async fn cleanup_completion(
    _config: &Config,
    child: &mut Child,
    failure: CopyFailure,
) -> JobCompletion {
    #[cfg(test)]
    if let Some(gate) = &_config.cleanup_gate {
        gate.pause().await;
    }
    let reap_confirmed = terminate(child).await;
    #[cfg(test)]
    let reap_confirmed = reap_confirmed && !_config.fail_final_wait;
    JobCompletion::after_cleanup(failure, reap_confirmed)
}

async fn terminate(child: &mut Child) -> bool {
    let _ = child.start_kill();
    child.wait().await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::{COPY_DEADLINE, Clipboard, CopyFailure, CopyState};
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command as StdCommand, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::task::Poll;
    use std::time::Duration;
    use tokio::time::{Instant, sleep, timeout as outer_timeout};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);
    const OUTER_LIMIT: Duration = Duration::from_secs(2);

    struct Fixture {
        path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("resonance-clipboard-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self { path }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn shell(script: &str, arguments: &[PathBuf]) -> Vec<OsString> {
        let mut args = vec![
            OsString::from("-c"),
            OsString::from(script),
            OsString::from("test"),
        ];
        args.extend(arguments.iter().map(|path| path.as_os_str().to_owned()));
        args
    }

    async fn wait_for_state(clipboard: &Clipboard, expected: CopyState) {
        let start = Instant::now();
        while clipboard.state() != expected {
            assert!(
                start.elapsed() < OUTER_LIMIT,
                "clipboard state timed out: expected {expected:?}, got {:?}",
                clipboard.state()
            );
            sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_for_pid(path: &Path) -> u32 {
        let start = Instant::now();
        loop {
            if let Ok(pid) = fs::read_to_string(path)
                && let Ok(pid) = pid.trim().parse()
            {
                return pid;
            }
            assert!(start.elapsed() < OUTER_LIMIT, "child pid timed out");
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn process_exists(pid: u32) -> bool {
        StdCommand::new("/bin/kill")
            .args([OsStr::new("-0"), OsStr::new(&pid.to_string())])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    async fn wait_for_process_exit(pid: u32) {
        let start = Instant::now();
        while process_exists(pid) {
            assert!(start.elapsed() < OUTER_LIMIT, "child remained alive");
            sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn production_uses_direct_pbcopy_with_exact_deadline() {
        let clipboard = Clipboard::new();
        assert_eq!(clipboard.config.executable, OsStr::new("pbcopy"));
        assert!(clipboard.config.args.is_empty());
        assert_eq!(clipboard.config.deadline, Duration::from_secs(1));
        assert_eq!(clipboard.config.deadline, COPY_DEADLINE);
    }

    #[tokio::test]
    async fn copies_exact_bytes_without_a_newline() {
        let fixture = Fixture::new();
        let output = fixture.path("copied");
        let mut clipboard = Clipboard::with_test_config(
            "/bin/sh",
            shell("cat > \"$1\"", std::slice::from_ref(&output)),
            Duration::from_millis(200),
        );
        let link = "resonance://join/private-test-capability";

        clipboard.copy(link).await;
        assert_eq!(clipboard.state(), CopyState::Copying);
        wait_for_state(&clipboard, CopyState::Copied).await;

        assert_eq!(fs::read(output).unwrap(), link.as_bytes());
    }

    #[tokio::test]
    async fn missing_executable_is_a_visible_spawn_failure() {
        let fixture = Fixture::new();
        let mut clipboard = Clipboard::with_test_config(
            fixture.path("missing-pbcopy"),
            Vec::new(),
            Duration::from_millis(100),
        );

        clipboard.copy("resonance://join/spawn-secret").await;
        wait_for_state(&clipboard, CopyState::Failed(CopyFailure::Spawn)).await;
    }

    #[tokio::test]
    async fn non_zero_exit_is_a_visible_failure() {
        let mut clipboard = Clipboard::with_test_config(
            "/bin/sh",
            shell("cat >/dev/null; exit 23", &[]),
            Duration::from_millis(200),
        );

        clipboard.copy("resonance://join/exit-secret").await;
        wait_for_state(&clipboard, CopyState::Failed(CopyFailure::Exit)).await;
    }

    #[tokio::test]
    async fn closed_stdin_is_a_visible_write_failure() {
        let mut clipboard =
            Clipboard::with_test_config("/usr/bin/true", Vec::new(), Duration::from_millis(500));
        let link = format!("resonance://join/{}", "write-secret".repeat(200_000));

        clipboard.copy(&link).await;
        wait_for_state(&clipboard, CopyState::Failed(CopyFailure::Write)).await;
    }

    #[tokio::test]
    async fn timeout_cleanup_finishes_before_state_and_replacement() {
        let mut clipboard = Clipboard::with_test_config(
            "/bin/sleep",
            vec![OsString::from("10")],
            Duration::from_millis(50),
        );

        clipboard.copy("timeout").await;
        assert_eq!(clipboard.state(), CopyState::Copying);
        wait_for_state(&clipboard, CopyState::Failed(CopyFailure::Timeout)).await;

        clipboard.config.executable = OsString::from("/bin/cat");
        clipboard.config.args.clear();
        clipboard.config.deadline = Duration::from_millis(200);
        clipboard.copy("replacement").await;
        wait_for_state(&clipboard, CopyState::Copied).await;
    }

    #[tokio::test]
    async fn explicit_cancellation_kills_reaps_and_awaits_the_job() {
        let fixture = Fixture::new();
        let pid_path = fixture.path("pid");
        let mut clipboard = Clipboard::with_test_config(
            "/bin/sh",
            shell(
                "echo $$ > \"$1\"; exec /bin/sleep 10",
                std::slice::from_ref(&pid_path),
            ),
            Duration::from_secs(1),
        );

        clipboard.copy("resonance://join/cancel-secret").await;
        let pid = wait_for_pid(&pid_path).await;
        assert_eq!(
            outer_timeout(OUTER_LIMIT, clipboard.cancel())
                .await
                .expect("cancellation must be bounded"),
            Ok(())
        );

        assert_eq!(clipboard.state(), CopyState::Failed(CopyFailure::Cancelled));
        assert!(!process_exists(pid), "cancelled child must be reaped");
    }

    #[tokio::test]
    async fn replacement_has_no_overlap_or_stale_result() {
        let fixture = Fixture::new();
        let old_pid = fixture.path("old-pid");
        let overlap = fixture.path("overlap");
        let copied = fixture.path("copied");
        let script = concat!(
            "input=$(cat); ",
            "if [ \"$input\" = old ]; then echo $$ > \"$1\"; exec /bin/sleep 10; fi; ",
            "if /bin/kill -0 \"$(cat \"$1\")\" 2>/dev/null; then echo yes > \"$2\"; exit 42; fi; ",
            "printf %s \"$input\" > \"$3\""
        );
        let mut clipboard = Clipboard::with_test_config(
            "/bin/sh",
            shell(script, &[old_pid.clone(), overlap.clone(), copied.clone()]),
            Duration::from_millis(300),
        );

        clipboard.copy("old").await;
        let pid = wait_for_pid(&old_pid).await;
        outer_timeout(OUTER_LIMIT, clipboard.copy("new"))
            .await
            .expect("replacement must await bounded cancellation");
        wait_for_state(&clipboard, CopyState::Copied).await;
        sleep(Duration::from_millis(100)).await;

        assert!(!process_exists(pid), "old child must be reaped first");
        assert!(!overlap.exists(), "new child overlapped the old child");
        assert_eq!(fs::read(copied).unwrap(), b"new");
        assert_eq!(clipboard.state(), CopyState::Copied);
    }

    #[tokio::test]
    async fn dropped_replacement_keeps_ownership_until_the_old_job_is_reaped() {
        let fixture = Fixture::new();
        let old_pid = fixture.path("old-pid");
        let runs = fixture.path("runs");
        let output = fixture.path("copied");
        let script = concat!(
            "input=$(cat); ",
            "if [ \"$input\" = old ]; then echo $$ > \"$1\"; exec /bin/sleep 10; fi; ",
            "printf '%s\\n' \"$input\" >> \"$2\"; ",
            "printf %s \"$input\" > \"$3\""
        );
        let (mut clipboard, gate) = Clipboard::with_test_cleanup_gate(
            "/bin/sh",
            shell(script, &[old_pid.clone(), runs.clone(), output.clone()]),
            Duration::from_secs(30),
        );

        clipboard.copy("old").await;
        let pid = wait_for_pid(&old_pid).await;
        let mut discarded_copy = Box::pin(clipboard.copy("discarded"));
        tokio::select! {
            () = gate.wait_until_reached() => {}
            () = &mut discarded_copy => panic!("replacement completed before cleanup was released"),
        }
        assert!(
            process_exists(pid),
            "old child must remain alive at the gate"
        );
        assert!(!runs.exists(), "dropped replacement must not spawn");
        assert!(!output.exists(), "dropped replacement must not copy");
        drop(discarded_copy);

        let mut final_copy = Box::pin(clipboard.copy("final"));
        assert!(matches!(futures::poll!(&mut final_copy), Poll::Pending));
        assert!(process_exists(pid), "old child must still be owned");
        assert!(!runs.exists(), "final copy must wait before spawning");
        assert!(!output.exists(), "final copy must wait before writing");

        gate.release();
        outer_timeout(OUTER_LIMIT, final_copy)
            .await
            .expect("final copy must start after cleanup is released");
        wait_for_state(&clipboard, CopyState::Copied).await;

        assert!(!process_exists(pid), "old child must be reaped first");
        assert_eq!(fs::read(runs).unwrap(), b"final\n");
        assert_eq!(fs::read(output).unwrap(), b"final");
    }

    #[tokio::test]
    async fn drop_falls_back_to_kill_on_drop() {
        let fixture = Fixture::new();
        let pid_path = fixture.path("pid");
        let mut clipboard = Clipboard::with_test_config(
            "/bin/sh",
            shell(
                "echo $$ > \"$1\"; exec /bin/sleep 10",
                std::slice::from_ref(&pid_path),
            ),
            Duration::from_secs(30),
        );

        clipboard.copy("resonance://join/drop-secret").await;
        let pid = wait_for_pid(&pid_path).await;
        drop(clipboard);

        wait_for_process_exit(pid).await;
    }

    #[tokio::test]
    async fn unconfirmed_reap_blocks_replacement_and_preserves_wait_failure() {
        let fixture = Fixture::new();
        let pid_path = fixture.path("pid");
        let output = fixture.path("copied");
        fs::write(&output, b"unchanged").unwrap();
        let script = concat!(
            "input=$(cat); ",
            "if [ \"$input\" = old ]; then echo $$ > \"$1\"; exec /bin/sleep 10; fi; ",
            "printf %s \"$input\" > \"$2\""
        );
        let mut clipboard = Clipboard::with_test_final_wait_failure(
            "/bin/sh",
            shell(script, &[pid_path.clone(), output.clone()]),
            Duration::from_secs(30),
        );

        clipboard.copy("old").await;
        let pid = wait_for_pid(&pid_path).await;
        outer_timeout(OUTER_LIMIT, clipboard.copy("replacement"))
            .await
            .expect("unconfirmed cleanup must remain bounded");

        assert!(
            !process_exists(pid),
            "the real child must still be cleaned up"
        );
        assert_eq!(clipboard.state(), CopyState::Failed(CopyFailure::Wait));
        sleep(Duration::from_millis(50)).await;
        assert_eq!(fs::read(&output).unwrap(), b"unchanged");

        clipboard.copy("later").await;
        assert_eq!(clipboard.state(), CopyState::Failed(CopyFailure::Wait));
        sleep(Duration::from_millis(50)).await;
        assert_eq!(fs::read(output).unwrap(), b"unchanged");
        assert_eq!(clipboard.cancel().await, Err(CopyFailure::Wait));
    }

    #[tokio::test]
    async fn diagnostics_never_contain_the_link() {
        let secret = "resonance://join/diagnostic-secret";
        let mut clipboard = Clipboard::with_test_config(
            "/bin/sh",
            shell("exec /bin/sleep 10", &[]),
            Duration::from_millis(30),
        );

        clipboard.copy(secret).await;
        assert!(!format!("{clipboard:?}").contains(secret));
        wait_for_state(&clipboard, CopyState::Failed(CopyFailure::Timeout)).await;

        for failure in [
            CopyFailure::Spawn,
            CopyFailure::Write,
            CopyFailure::Exit,
            CopyFailure::Wait,
            CopyFailure::Timeout,
            CopyFailure::Cancelled,
        ] {
            assert!(!format!("{failure:?}").contains(secret));
            assert!(!failure.to_string().contains(secret));
            assert!(!format!("{:?}", CopyState::Failed(failure)).contains(secret));
        }
        assert!(!format!("{clipboard:?}").contains(secret));
    }
}
