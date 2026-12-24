//! The agent's process: its three streams, each on a thread, and the end of its whole process tree
//! (`taskkill /T` on Windows, the process group elsewhere). Ported from SolidCraft's `process.rs`.

use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::client::Options;
use crate::lines::{Line, LineReader, MAX_LINE_BYTES};
use crate::program::{Program, resolve, search_dirs};

/// How much of standard error is kept for an error message.
const STDERR_BYTES: usize = 64 * 1024;
/// Lines read and not yet taken by the caller; more make the agent wait.
const WAITING_LINES: usize = 32;
/// How long a killed process gets to go.
const KILL_WAIT: Duration = Duration::from_secs(1);
/// The most read of what [`output_within`]'s program prints.
const OUTPUT_BYTES: u64 = 4 * 1024;

pub(crate) type Wake = Arc<dyn Fn() + Send + Sync>;

pub(crate) enum FromAgent {
    Line(Line),
    /// Standard output is closed.
    Ended,
}

pub(crate) struct Process {
    child: Option<Child>,
    input: Option<Sender<String>>,
    output: Option<Receiver<FromAgent>>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    stderr_done: Arc<AtomicBool>,
    /// Told when the thread that ends the process tree is done.
    ended: Option<Receiver<()>>,
    grace: Duration,
    end_limit: Duration,
}

impl Process {
    pub fn spawn(program: &Program, options: &Options) -> Result<Self, String> {
        let dirs = search_dirs();
        let resolved = resolve(program, &dirs).map_err(|e| e.to_string())?;
        let cwd: &Path = &options.cwd;
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(format!("the working folder is not a folder: {}", cwd.display()));
        }
        let mut command = Command::new(&resolved.path);
        command.args(&resolved.args).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Ok(path) = std::env::join_paths(&dirs) {
            command.env("PATH", path);
        }
        for name in &options.env_remove {
            command.env_remove(name);
        }
        own_group(&mut command);
        let mut child = command.spawn().map_err(|e| format!("{}: {e}", resolved.path.display()))?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let mut process = Self {
            child: Some(child),
            input: None,
            output: None,
            stderr: Arc::default(),
            stderr_done: Arc::default(),
            ended: None,
            grace: options.limits.grace,
            end_limit: options.limits.end,
        };
        // On a failure from here on, dropping `process` ends the child.
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            return Err("the agent's streams could not be opened".to_string());
        };
        process.input = Some(write_to(stdin)?);
        process.output = Some(read_from(stdout, options.wake.clone())?);
        keep_tail(stderr, Arc::clone(&process.stderr), Arc::clone(&process.stderr_done))?;
        Ok(process)
    }

    /// Queue one message as a line. False when the process no longer takes any.
    pub fn send(&self, value: &Value) -> bool {
        let mut line = value.to_string();
        line.push('\n');
        self.input.as_ref().is_some_and(|input| input.send(line).is_ok())
    }

    /// The next thing the agent said, without waiting.
    pub fn receive(&self) -> Option<FromAgent> {
        self.output.as_ref()?.try_recv().ok()
    }

    /// The exit code once the agent's own process has ended; the inner `None` for a signal.
    pub fn exit(&mut self) -> Option<Option<i32>> {
        self.child.as_mut()?.try_wait().ok().flatten().map(|status| status.code())
    }

    pub fn stderr_done(&self) -> bool {
        self.stderr_done.load(Ordering::Acquire)
    }

    /// The end of what the agent wrote on standard error.
    pub fn stderr(&self) -> String {
        let bytes: Vec<u8> = self.stderr.lock().map(|tail| tail.iter().copied().collect()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).trim().to_string()
    }

    /// The agent ended by itself: end what it left behind now, while its group is still its own.
    pub fn leader_ended(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill_tree(&mut child, true);
        }
    }

    /// Close the agent's input and end its process tree after the grace time, without waiting here.
    pub fn end(&mut self) {
        self.input = None;
        self.output = None;
        let Some(child) = self.child.take() else { return };
        let grace = self.grace;
        let shared = Arc::new(Mutex::new(Some(child)));
        let moved = Arc::clone(&shared);
        let (done, finished) = channel();
        let started = thread::Builder::new().name("acp-end".into()).spawn(move || {
            end_tree(&moved, grace);
            let _ = done.send(());
        });
        match started {
            Ok(_) => self.ended = Some(finished),
            // No thread to be had: end it here, at once.
            Err(_) => end_tree(&shared, Duration::ZERO),
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.end();
        if let Some(finished) = self.ended.take() {
            let _ = finished.recv_timeout(self.end_limit);
        }
    }
}

/// What a program that prints and ends writes on standard output, such as with `--version`. `None`
/// when it cannot be started, fails, or has not ended within `limit`; then its tree is ended.
pub(crate) fn output_within(mut command: Command, limit: Duration) -> Option<String> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    own_group(&mut command);
    let mut child = command.spawn().ok()?;
    let (sender, printed) = channel();
    if let Some(stdout) = child.stdout.take() {
        thread::Builder::new()
            .name("acp-output".into())
            .spawn(move || {
                let mut text = Vec::new();
                let _ = stdout.take(OUTPUT_BYTES).read_to_end(&mut text);
                let _ = sender.send(text);
            })
            .ok();
    }
    let exited = wait_for(&mut child, limit);
    if !exited {
        kill_tree(&mut child, false);
        wait_for(&mut child, KILL_WAIT);
    }
    let succeeded = exited && child.try_wait().ok().flatten().is_some_and(|status| status.success());
    let text = printed.recv_timeout(KILL_WAIT).ok()?;
    succeeded.then(|| String::from_utf8_lossy(&text).into_owned())
}

fn end_tree(shared: &Mutex<Option<Child>>, grace: Duration) {
    let Some(mut child) = shared.lock().ok().and_then(|mut slot| slot.take()) else { return };
    let exited = wait_for(&mut child, grace);
    kill_tree(&mut child, exited);
    wait_for(&mut child, KILL_WAIT);
}

/// Whether the process ended within `limit`.
fn wait_for(child: &mut Child, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn own_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(windows)]
fn own_group(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW: no console window flashes up beside the app.
    command.creation_flags(0x0800_0000);
}

#[cfg(not(any(unix, windows)))]
fn own_group(_command: &mut Command) {}

/// End the agent's process group: asked first, then killed. `exited` is whether the agent's own
/// process has already ended.
#[cfg(unix)]
fn kill_tree(child: &mut Child, exited: bool) {
    use rustix::process::{Pid, Signal, kill_process_group};
    if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw)
        && kill_process_group(group, Signal::TERM).is_ok()
    {
        if exited {
            thread::sleep(Duration::from_millis(50));
        } else {
            wait_for(child, KILL_WAIT);
        }
        let _ = kill_process_group(group, Signal::KILL);
    }
    if !exited {
        let _ = child.kill();
    }
}

/// End the agent and what it started. `taskkill /T` finds the children through their living
/// parent, so what an agent that ended by itself left behind is not reached.
#[cfg(not(unix))]
fn kill_tree(child: &mut Child, exited: bool) {
    if exited {
        return;
    }
    #[cfg(windows)]
    taskkill(child.id());
    let _ = child.kill();
}

#[cfg(windows)]
fn taskkill(pid: u32) {
    let root = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).filter(|root| root.is_absolute());
    let tool = root.unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows")).join("System32").join("taskkill.exe");
    let mut command = Command::new(tool);
    command.args(["/T", "/F", "/PID", &pid.to_string()]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    own_group(&mut command);
    if let Ok(mut killing) = command.spawn()
        && !wait_for(&mut killing, KILL_WAIT * 2)
    {
        let _ = killing.kill();
    }
}

fn thread_failed(e: std::io::Error) -> String {
    format!("no thread for the agent: {e}")
}

/// A thread that writes queued lines to the agent; the input closes when the sender is dropped.
fn write_to(mut stdin: ChildStdin) -> Result<Sender<String>, String> {
    let (input, queued) = channel::<String>();
    thread::Builder::new()
        .name("acp-write".into())
        .spawn(move || {
            for line in queued {
                if stdin.write_all(line.as_bytes()).and_then(|()| stdin.flush()).is_err() {
                    break;
                }
            }
        })
        .map_err(thread_failed)?;
    Ok(input)
}

/// A thread that reads the agent's lines.
fn read_from(stdout: ChildStdout, wake: Option<Wake>) -> Result<Receiver<FromAgent>, String> {
    let (sender, receiver) = sync_channel(WAITING_LINES);
    thread::Builder::new().name("acp-read".into()).spawn(move || forward(stdout, &sender, wake.as_ref())).map_err(thread_failed)?;
    Ok(receiver)
}

fn forward(stdout: ChildStdout, sender: &SyncSender<FromAgent>, wake: Option<&Wake>) {
    let pass = |message: FromAgent| {
        let taken = sender.send(message).is_ok();
        if let Some(wake) = wake {
            wake();
        }
        taken
    };
    let mut lines = LineReader::new(BufReader::new(stdout), MAX_LINE_BYTES);
    while let Some(line) = lines.next_line() {
        if !pass(FromAgent::Line(line)) {
            return;
        }
    }
    pass(FromAgent::Ended);
}

/// A thread that keeps the last [`STDERR_BYTES`] of standard error.
fn keep_tail(mut stderr: ChildStderr, tail: Arc<Mutex<VecDeque<u8>>>, done: Arc<AtomicBool>) -> Result<(), String> {
    thread::Builder::new()
        .name("acp-stderr".into())
        .spawn(move || {
            let mut chunk = [0_u8; 4096];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        let Ok(mut tail) = tail.lock() else { break };
                        tail.extend(chunk.iter().take(read));
                        let over = tail.len().saturating_sub(STDERR_BYTES);
                        tail.drain(..over);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            done.store(true, Ordering::Release);
        })
        .map_err(thread_failed)?;
    Ok(())
}
