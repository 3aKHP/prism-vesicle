use std::{
    env,
    ffi::OsString,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
use process_wrap::tokio::{ChildWrapper, CommandWrap};
#[cfg(windows)]
use process_wrap::tokio::{CreationFlags, JobObject, KillOnDrop};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
    task::JoinHandle,
    time,
};
use vesicle_permissions::ProcessExecutionPlan;

use crate::{executable, shell_profile::build_process_command};

pub use vesicle_permissions::{PROCESS_ENV_POLICY_VERSION, PROCESS_RUNTIME_POLICY_VERSION};
pub const DEFAULT_PROCESS_TIMEOUT_MS: u32 = 120_000;
pub const MAX_PROCESS_TIMEOUT_MS: u32 = 600_000;
pub const MAX_PROCESS_STREAM_BYTES: usize = 256 * 1024;
pub(crate) const MAX_TAIL_CHARS: usize = 8_192;
const ENV_KEYS: [&str; 14] = [
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "WINDIR",
    "COMSPEC",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "XDG_CONFIG_HOME",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "TERM",
];

pub fn build_process_environment(
    source: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    source
        .into_iter()
        .filter_map(|(key, value)| {
            ENV_KEYS
                .iter()
                .find(|name| executable::env_key_eq(&key, name))
                .map(|name| ((*name).into(), value))
        })
        .collect()
}

#[derive(Clone)]
pub struct ProcessCancellation(watch::Sender<bool>);

impl Default for ProcessCancellation {
    fn default() -> Self {
        Self(watch::Sender::new(false))
    }
}

impl ProcessCancellation {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub async fn cancelled(&self) {
        let _ = self.0.subscribe().wait_for(|cancelled| *cancelled).await;
    }
}

#[derive(Default)]
pub struct ProcessOptions {
    pub cancellation: ProcessCancellation,
    pub env: Option<Vec<(OsString, OsString)>>,
    pub additional_env: Vec<(OsString, OsString)>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessOutput {
    pub stdout: String,
    pub stderr: String,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessExecutionResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub aborted: bool,
    #[serde(flatten)]
    pub output: ProcessOutput,
}

pub struct ProcessExecutionHandle {
    pub pid: u32,
    result: JoinHandle<io::Result<ProcessExecutionResult>>,
    cancellation: ProcessCancellation,
    capture: Arc<Captures>,
    started: Instant,
}

impl ProcessExecutionHandle {
    pub async fn wait(&mut self) -> io::Result<ProcessExecutionResult> {
        (&mut self.result).await?
    }

    pub fn progress(&self) -> (u64, ProcessOutput) {
        (elapsed_ms(self.started), self.capture.output(false))
    }
}

impl Drop for ProcessExecutionHandle {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

pub fn start_process_plan(
    root: &Path,
    plan: &ProcessExecutionPlan,
    mut options: ProcessOptions,
) -> Result<ProcessExecutionHandle, String> {
    let argv = build_process_command(plan)?;
    options.additional_env.clear();
    start(root, &argv, plan.timeout_ms, options, Some(&plan.shell))
}

pub async fn execute_process_plan(
    root: &Path,
    plan: &ProcessExecutionPlan,
    options: ProcessOptions,
) -> Result<ProcessExecutionResult, String> {
    start_process_plan(root, plan, options)?
        .wait()
        .await
        .map_err(|error| error.to_string())
}

pub async fn execute_process_argv(
    root: &Path,
    argv: &[String],
    timeout_ms: u32,
    options: ProcessOptions,
) -> Result<ProcessExecutionResult, String> {
    if argv.first().is_none_or(String::is_empty) {
        return Err("executeProcessArgv requires a non-empty argv.".into());
    }
    start(root, argv, timeout_ms, options, None)?
        .wait()
        .await
        .map_err(|error| error.to_string())
}

fn start(
    root: &Path,
    argv: &[String],
    timeout_ms: u32,
    options: ProcessOptions,
    shell: Option<&str>,
) -> Result<ProcessExecutionHandle, String> {
    if !(1..=MAX_PROCESS_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(format!(
            "timeoutMs must be an integer from 1 to {MAX_PROCESS_TIMEOUT_MS}."
        ));
    }
    let started = Instant::now();
    let mut env =
        build_process_environment(options.env.unwrap_or_else(|| env::vars_os().collect()));
    env.extend(options.additional_env);
    // A resolved path allows std to use posix_spawn with the filtered PATH
    // and keeps executable search out of the Windows launcher.
    let program = if shell.is_some() {
        argv[0].as_str().into()
    } else {
        executable::resolve(root, &argv[0], &env).map_err(|error| error.to_string())?
    };
    let mut command = CommandWrap::with_new(&program, |command| {
        command
            .current_dir(root)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        if shell == Some("cmd") {
            let (body, flags) = argv[1..].split_last().expect("cmd invocation");
            command.args(flags).raw_arg(format!("\"{body}\""));
            return;
        }
        command.args(&argv[1..]);
    });
    #[cfg(unix)]
    {
        command.wrap(ProcessGroup::leader());
    }
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        let is_cmd = program
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe"));
        if !is_cmd {
            command.wrap(CreationFlags(CREATE_NO_WINDOW));
        }
        command.wrap(KillOnDrop).wrap(JobObject);
    }
    let mut child = Tree(Some(command.spawn().map_err(|error| error.to_string())?));
    let pid = child.child().id().expect("spawned child PID");
    let stdout = child.child().stdout().take().expect("piped stdout");
    let stderr = child.child().stderr().take().expect("piped stderr");
    let capture = Arc::new(Captures::default());
    let buffers = Arc::clone(&capture);
    let cancellation = options.cancellation.clone();
    let result = tokio::spawn(async move {
        let drain = async {
            tokio::try_join!(
                capture_stream(stdout, &buffers.stdout),
                capture_stream(stderr, &buffers.stderr)
            )?;
            Ok::<_, io::Error>(())
        };
        let lifecycle = supervise(child, started, timeout_ms, options.cancellation);
        tokio::pin!(drain, lifecycle);
        let (exit, timed_out, aborted) = tokio::select! {
            result = &mut lifecycle => {
                let status = result?;
                // A detached process can keep inherited pipes open after the tree is gone.
                let _ = time::timeout(Duration::from_secs(1), &mut drain).await.ok().transpose()?;
                status
            }
            output = &mut drain => {
                output?;
                lifecycle.await?
            }
        };
        Ok(ProcessExecutionResult {
            exit_code: exit.code(),
            duration_ms: elapsed_ms(started),
            timed_out,
            aborted,
            output: buffers.output(true),
        })
    });
    Ok(ProcessExecutionHandle {
        pid,
        result,
        cancellation,
        capture,
        started,
    })
}

struct Tree(Option<Box<dyn ChildWrapper>>);

impl Tree {
    fn child(&mut self) -> &mut dyn ChildWrapper {
        self.0.as_deref_mut().expect("live process tree")
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.start_kill();
        }
    }
}

async fn supervise(
    mut tree: Tree,
    started: Instant,
    timeout_ms: u32,
    cancellation: ProcessCancellation,
) -> io::Result<(ExitStatus, bool, bool)> {
    let child = tree.child();
    let timeout =
        time::sleep_until((started + Duration::from_millis(u64::from(timeout_ms))).into());
    let (timed_out, aborted) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => (false, true),
        status = wait_for_leader(child) => { status?; (false, false) },
        _ = timeout => (true, false),
    };
    terminate_tree(child).await?;
    let status = time::timeout(Duration::from_secs(5), wait_for_leader(child)).await??;
    tree.0.take();
    Ok((status, timed_out, aborted))
}

// The wrappers' async wait can block on descendants after the leader has exited.
async fn wait_for_leader(child: &mut dyn ChildWrapper) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        time::sleep(Duration::from_millis(10)).await;
    }
}

async fn terminate_tree(child: &mut dyn ChildWrapper) -> io::Result<()> {
    #[cfg(unix)]
    {
        match child.signal(libc::SIGTERM) {
            Ok(()) => time::sleep(Duration::from_millis(250)).await,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    match child.start_kill() {
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        result => result,
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

#[derive(Default)]
struct Captures {
    stdout: Mutex<Capture>,
    stderr: Mutex<Capture>,
}

impl Captures {
    fn output(&self, include_full_text: bool) -> ProcessOutput {
        let stdout = self.stdout.lock().expect("stdout capture");
        let stderr = self.stderr.lock().expect("stderr capture");
        ProcessOutput {
            stdout: if include_full_text {
                stdout.text()
            } else {
                String::new()
            },
            stderr: if include_full_text {
                stderr.text()
            } else {
                String::new()
            },
            stdout_tail: stdout.tail.clone(),
            stderr_tail: stderr.tail.clone(),
            stdout_bytes: stdout.bytes,
            stderr_bytes: stderr.bytes,
            stdout_truncated: stdout.truncated(),
            stderr_truncated: stderr.truncated(),
        }
    }
}

#[derive(Default)]
struct Capture {
    prefix: Vec<u8>,
    bytes: u64,
    tail: String,
    decoded: bool,
}

impl Capture {
    fn truncated(&self) -> bool {
        self.bytes > self.prefix.len() as u64
    }

    fn text(&self) -> String {
        let mut bytes = self.prefix.as_slice();
        if self.truncated()
            && let Some(invalid) = bytes.utf8_chunks().last().map(|chunk| chunk.invalid())
            && !invalid.is_empty()
            && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none())
        {
            bytes = &bytes[..bytes.len() - invalid.len()];
        }
        String::from_utf8_lossy(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes))
            .into_owned()
    }

    fn append_tail(&mut self, text: &str) {
        if !text.is_empty() {
            self.tail.push_str(if self.decoded {
                text
            } else {
                text.strip_prefix('\u{feff}').unwrap_or(text)
            });
            self.decoded = true;
        }
    }

    fn trim_tail(&mut self) {
        let mut units = 0;
        let start = self.tail.char_indices().rev().find_map(|(index, ch)| {
            units += ch.len_utf16();
            (units > MAX_TAIL_CHARS).then_some(index + ch.len_utf8())
        });
        if let Some(start) = start {
            self.tail.drain(..start);
        }
    }
}

async fn capture_stream(
    mut reader: impl AsyncRead + Unpin,
    capture: &Mutex<Capture>,
) -> io::Result<()> {
    let mut buffer = [0; 16 * 1024];
    let mut pending = 0;
    loop {
        let bytes_read = reader.read(&mut buffer[pending..]).await?;
        let mut state = capture.lock().expect("stream capture");
        if bytes_read == 0 {
            if pending > 0 {
                state.append_tail("\u{fffd}");
                state.trim_tail();
            }
            return Ok(());
        }
        state.bytes += bytes_read as u64;
        let keep = bytes_read.min(MAX_PROCESS_STREAM_BYTES - state.prefix.len());
        state
            .prefix
            .extend_from_slice(&buffer[pending..pending + keep]);
        let available = pending + bytes_read;
        pending = 0;
        let mut consumed = 0;
        for chunk in buffer[..available].utf8_chunks() {
            state.append_tail(chunk.valid());
            let invalid = chunk.invalid();
            consumed += chunk.valid().len() + invalid.len();
            if invalid.is_empty() {
                continue;
            }
            if consumed == available
                && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none())
            {
                pending = invalid.len();
            } else {
                state.append_tail("\u{fffd}");
            }
        }
        buffer.copy_within(available - pending..available, 0);
        state.trim_tail();
    }
}
