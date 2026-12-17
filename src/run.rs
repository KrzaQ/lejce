//! Running an engine: one process serves one conversation and stays alive
//! between messages, so that the program does not pay the start-up time
//! for each message. Each engine runs in its own process group, so that
//! cancelling stops the tools it started too. Windows has no process
//! groups: there cancelling stops the engine's process tree.

use crate::activity::Activity;
use crate::detached::{self, Markers};
use crate::host::{self, REMOTE_PID};
use crate::mcp::{self, McpServer};
use crate::question::{Answer, Question};
use crate::{claude, codex, pi, Engine, Forward, Host};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{error, fmt};

/// Writes a line to the engine: the engines' answers to its requests go
/// this way, so that a remote engine gets them after a dropped connection
/// too.
pub(crate) type Reply<'a> = dyn FnMut(&Value) -> io::Result<()> + 'a;

/// The tools of a conversation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tools {
    /// The engine's own tools to keep, by the engine's names: "WebSearch"
    /// or "Bash" for Claude Code, "bash" for pi. None keeps all of them,
    /// as when the user runs the engine in a terminal. Engines judge each
    /// call with their own permission rules.
    pub builtin: Option<Vec<String>>,
    /// MCP servers, with all their tools.
    pub servers: Vec<McpServer>,
    /// Claude Code: also the MCP servers that its own settings name on the
    /// engine's machine. False keeps only `servers`. pi and Codex always
    /// load the servers in their own settings: pi registers `servers` with
    /// its own MCP support, so it cannot turn that support off.
    pub own_servers: bool,
    pub permissions: Permissions,
}

/// Which engine session a conversation uses. The program keeps the
/// conversation's history itself; the engine's session only saves sending
/// it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Session {
    /// No session: the engine saves nothing.
    None,
    /// A new session with this id (`new_session_id`).
    New(String),
    /// The session with this id, from an earlier process. If the engine
    /// no longer has it, the conversation ends with `Error::SessionGone`.
    Resume(String),
}

/// Who decides whether a tool call may run, when the engine's own rules
/// (the user's allow and deny lists) do not settle it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Permissions {
    /// The engine's classifier judges each call (Claude Code's "auto"
    /// mode). Nobody is asked.
    #[default]
    Auto,
    /// The user: each such call becomes a `Question` with no options for
    /// the program's `ask`, and `Answer::Yes` lets it run. Claude Code
    /// sends these over its own output (`--permission-prompt-tool stdio`),
    /// so it works over SSH too. pi gets an extension (pi-ask.ts) that asks
    /// before every tool call; its other extensions still judge each call.
    Ask,
}

/// How to start an engine for a conversation.
#[derive(Clone, Debug)]
pub struct Setup {
    pub engine: Engine,
    /// Where the engine runs. Its folder is the project the engine sees.
    pub host: Host,
    /// The engine's model name.
    pub model: String,
    /// Claude Code's `--effort`, pi's `--thinking`.
    pub effort: Option<String>,
    pub system: String,
    /// True: keep the engine's own system prompt and the folder's
    /// CLAUDE.md or AGENTS.md, and add `system` to them. False: `system`
    /// replaces them, so no project changes the answer.
    pub project: bool,
    /// None: no tools at all.
    pub tools: Option<Tools>,
    pub session: Session,
    /// Turn off the user's own hooks for this engine (Claude Code's
    /// `disableAllHooks`). Hooks that bind every session in a folder to
    /// something, a chat bot for example, should not catch the program's
    /// sessions. pi keeps its extensions: they guard the tools.
    pub disable_hooks: bool,
    /// A folder of the program's own where Lejce may write files that the
    /// engine reads (pi's extension for MCP servers).
    pub files: PathBuf,
}

/// The end of one message. The activity comes even when the message
/// failed: the tokens were used.
pub struct Outcome {
    pub activity: Activity,
    pub answer: Result<String, Error>,
}

#[derive(Debug)]
pub enum Error {
    /// The setup cannot work: a server that cannot be forwarded, say.
    Setup(String),
    /// Starting the engine, or talking to it, failed.
    Io { doing: String, error: io::Error },
    /// The program cancelled the conversation.
    Cancelled,
    /// The engine no longer has the session to resume. Start a new one and
    /// send the history again.
    SessionGone,
    /// The engine reported an error, or quit with one.
    Failed { engine: Engine, message: String },
    /// The engine ended without an answer. `stderr` is what it wrote there.
    NoAnswer { engine: Engine, stderr: String },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Setup(message) => f.write_str(message),
            Error::Io { doing, error } => write!(f, "{doing}: {error}"),
            Error::Cancelled => write!(f, "cancelled"),
            Error::SessionGone => write!(f, "the engine no longer has this session"),
            Error::Failed { engine, message } => write!(f, "{engine} failed: {message}"),
            Error::NoAnswer { engine, stderr } => write!(f, "{engine} gave no answer: {stderr}"),
        }
    }
}

impl error::Error for Error {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Error::Io { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// An engine process, so that it can be cancelled.
struct Running {
    /// The conversation's key: its first local process.
    pid: u32,
    /// The local process now: the engine, or ssh for a remote engine. A
    /// remote engine gets a new ssh after a dropped connection.
    local: u32,
    cancelled: bool,
    remote: Option<Remote>,
}

/// A remote engine's process group. Ending the local ssh leaves it
/// running, so Lejce stops it over a connection of its own.
#[derive(Clone)]
struct Remote {
    host: Host,
    /// The engine's pid there, once the remote shell reports it; it leads
    /// the group.
    pid: Arc<Mutex<Option<u32>>>,
}

impl Remote {
    /// Sends `signal` to the group, waiting up to two seconds for its pid.
    fn signal(&self, signal: &str) {
        let started = Instant::now();
        let pid = loop {
            if let Some(pid) = *self.pid.lock().unwrap() {
                break pid;
            }
            if started.elapsed() > Duration::from_secs(2) {
                eprintln!("engine: the remote process id is unknown; it may still run");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let _ = self
            .host
            .signal_group(pid, signal)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    /// SIGTERM now, and SIGKILL a second later on another thread.
    fn stop(&self) {
        self.signal("TERM");
        let remote = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            remote.signal("KILL");
        });
    }
}

static RUNNING: Mutex<Vec<Running>> = Mutex::new(Vec::new());

/// Stops every engine this program runs: the engines, their tool servers
/// and the tools they run, so nothing more happens after the user cancels.
/// Their conversations end with `Error::Cancelled`.
pub fn cancel_all() {
    let pids: Vec<u32> = RUNNING.lock().unwrap().iter().map(|r| r.pid).collect();
    pids.into_iter().for_each(cancel);
}

/// Stops one engine's process group: SIGTERM, and SIGKILL a second later
/// if any of it is still there. A remote engine's group is stopped on its
/// machine too, from another thread, so that the caller does not wait for
/// the connection.
fn cancel(pid: u32) {
    let (local, remote) = {
        let mut running = RUNNING.lock().unwrap();
        match running.iter_mut().find(|r| r.pid == pid) {
            Some(r) => {
                r.cancelled = true;
                (r.local, r.remote.clone())
            }
            None => return,
        }
    };
    eprintln!("engine: cancelling process group {local}");
    if let Some(remote) = remote {
        std::thread::spawn(move || remote.stop());
    }
    signal_group(local, "TERM");
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        signal_group(local, "KILL");
    });
}

/// The local process of conversation `pid` is now `local`.
fn set_local(pid: u32, local: u32) {
    if let Some(r) = RUNNING.lock().unwrap().iter_mut().find(|r| r.pid == pid) {
        r.local = local;
    }
}

fn signal_group(pid: u32, signal: &str) {
    let _ = host::signal_local_group(pid, signal)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn cancelled(pid: u32) -> bool {
    RUNNING
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.pid == pid && r.cancelled)
}

/// Cancels one conversation from another thread.
#[derive(Clone, Copy, Debug)]
pub struct Canceller {
    pid: u32,
}

impl Canceller {
    /// Stops the engine and the tools it runs. The conversation's current
    /// message ends with `Error::Cancelled`, and the conversation with it;
    /// resume its session in a new one.
    pub fn cancel(&self) {
        cancel(self.pid);
    }
}

/// A new session id for `Session::New`: a random UUID, which every engine
/// takes.
pub fn new_session_id() -> String {
    let mut bytes = [0u8; 16];
    crate::random::fill(&mut bytes);
    // Version 4, variant 1 (RFC 9562).
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// One message on a new engine, then the engine quits: `Session::None`
/// for a request that needs no history.
///
/// `progress` gets what the engine does while it runs (thinking, tool
/// calls, tokens), at most ten times a second, and once more at the end.
/// `ask` asks the user a question from the engine (pi's extensions ask
/// this way) and waits for the answer. Both run on the calling thread.
pub fn run(
    setup: &Setup,
    message: &str,
    progress: &dyn Fn(&Activity),
    ask: &dyn Fn(&Question) -> Answer,
) -> Outcome {
    let mut conversation = match Conversation::open(setup) {
        Ok(c) => c,
        Err(error) => {
            return Outcome {
                activity: Activity::new(setup.engine, &[]),
                answer: Err(error),
            }
        }
    };
    let mut outcome = conversation.send(message, progress, ask);
    let engine = setup.engine;
    let (status, stderr, was_cancelled) = conversation.finish();
    outcome.answer = outcome.answer.and_then(|answer| {
        // A cancel that came after the answer still counts: the program
        // dropped the answer already.
        if was_cancelled {
            return Err(Error::Cancelled);
        }
        match status {
            Ok(s) if !s.success() => Err(Error::Failed {
                engine,
                message: stderr,
            }),
            _ => Ok(answer),
        }
    });
    outcome
}

/// A running engine with its conversation.
pub struct Conversation {
    engine: Engine,
    /// The MCP servers' names, whose tools show without their prefix.
    servers: Vec<String>,
    session: Option<String>,
    /// pi: check at the first message that the resumed session exists.
    check_resume: bool,
    child: Child,
    /// The key in RUNNING: the first local process.
    pid: u32,
    input: Option<ChildStdin>,
    output: Output,
    /// What the engine wrote to its error output.
    errors: Arc<Mutex<String>>,
    reader: Option<JoinHandle<()>>,
    /// Over SSH: the engine that runs detached there.
    detached: Option<Detached>,
    messages: u64,
    /// Codex: the thread, the model it reports, and the effort per turn.
    thread: String,
    model: String,
    effort: Option<String>,
}

/// At most this much of the engine's error output is kept: the latest.
const ERRORS: usize = 16 * 1024;

/// The engine's output, line by line, with the bytes of the whole lines
/// read so far. A line that a dropped connection cut off does not count:
/// after a new connection it comes again, whole.
struct Output {
    reader: BufReader<ChildStdout>,
    offset: u64,
}

impl Iterator for Output {
    type Item = io::Result<String>;

    fn next(&mut self) -> Option<io::Result<String>> {
        let mut line = Vec::new();
        match self.reader.read_until(b'\n', &mut line) {
            Ok(0) => None,
            Ok(n) if line.ends_with(b"\n") => {
                self.offset += n as u64;
                line.pop();
                if line.ends_with(b"\r") {
                    line.pop();
                }
                Some(Ok(String::from_utf8_lossy(&line).into_owned()))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        }
    }
}

/// A remote engine that runs detached from its connection (`detached`).
struct Detached {
    destination: String,
    id: String,
    forwards: Vec<Forward>,
    /// What the current connection reports.
    markers: Arc<Markers>,
    /// The engine's process group there, shared with RUNNING.
    pid: Arc<Mutex<Option<u32>>>,
    /// The lines sent, each with the size of `in` once it is there, that
    /// the remote side has not confirmed yet.
    unconfirmed: VecDeque<(u64, String)>,
    /// The size of `in` once every line sent so far is there.
    sent: u64,
    /// The run's folder is gone: the remote machine restarted, say.
    gone: bool,
}

impl Detached {
    /// Forgets the lines that the remote side has confirmed.
    fn prune(&mut self) {
        let confirmed = self.markers.confirmed.load(Ordering::SeqCst);
        while self
            .unconfirmed
            .front()
            .is_some_and(|(end, _)| *end <= confirmed)
        {
            self.unconfirmed.pop_front();
        }
    }
}

/// A running local process: the engine, or ssh to the engine.
struct Link {
    child: Child,
    pid: u32,
    input: Option<ChildStdin>,
    stdout: ChildStdout,
    reader: JoinHandle<()>,
}

/// Starts `command` with its pipes. Its error output goes to `errors`,
/// except the lines that `markers` reads, and a `lejce-pid` line that
/// fills `remote_pid`.
fn spawn(
    mut command: Command,
    errors: &Arc<Mutex<String>>,
    markers: Option<Arc<Markers>>,
    remote_pid: Option<Arc<Mutex<Option<u32>>>>,
) -> io::Result<Link> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    let pid = child.id();
    let mut stderr = BufReader::new(child.stderr.take().expect("piped stderr"));
    let errors = Arc::clone(errors);
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        while matches!(stderr.read_line(&mut line), Ok(n) if n > 0) {
            if markers.as_ref().is_some_and(|m| m.read(&line)) {
                line.clear();
                continue;
            }
            // The remote shell's first line: the engine's pid.
            let reported = line
                .strip_prefix(REMOTE_PID)
                .and_then(|rest| rest.trim().parse::<u32>().ok());
            if let (Some(slot), Some(pid)) = (&remote_pid, reported) {
                let mut slot = slot.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(pid);
                    line.clear();
                    continue;
                }
            }
            let mut text = errors.lock().unwrap();
            text.push_str(&line);
            if text.len() > ERRORS * 2 {
                let mut cut = text.len() - ERRORS;
                while !text.is_char_boundary(cut) {
                    cut += 1;
                }
                text.drain(..cut);
            }
            line.clear();
        }
    });
    Ok(Link {
        input: child.stdin.take(),
        stdout: child.stdout.take().expect("piped stdout"),
        child,
        pid,
        reader,
    })
}

/// Starts a detached engine on `destination`: `line` is its command line.
fn start_detached(destination: &str, id: &str, line: &str) -> io::Result<()> {
    let mut start = host::ssh(destination, &detached::start(id), &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    start
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(detached::runner(id, line).as_bytes())?;
    let out = start.wait_with_output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

/// How long to wait before attempt `n` to connect again: soon at first,
/// then every half a minute.
fn backoff(n: u32) -> Duration {
    Duration::from_secs(match n {
        1 => 1,
        2 => 3,
        3 => 5,
        4 => 10,
        5 => 20,
        _ => 30,
    })
}

/// The setup as the engine's machine sees it, and the ports to forward
/// there. On this machine it stays as it is.
fn remote(setup: &Setup) -> Result<(Setup, Vec<Forward>), Error> {
    let mut setup = setup.clone();
    let mut forwards = Vec::new();
    if setup.host.is_remote() {
        if let Some(tools) = setup.tools.as_mut() {
            let (servers, ports) = mcp::forward(&tools.servers).map_err(Error::Setup)?;
            tools.servers = servers;
            forwards = ports;
        }
    }
    Ok((setup, forwards))
}

impl Conversation {
    /// Starts the engine. It waits for the first message.
    pub fn open(setup: &Setup) -> Result<Conversation, Error> {
        let engine = setup.engine;
        let io = |doing: String| move |error| Error::Io { doing, error };
        // A remote engine reaches local servers through forwarded ports.
        let (setup, forwards) = &remote(setup)?;
        let (args, env) = match engine {
            Engine::Claude => (claude::args(setup), claude::env()),
            Engine::Pi => pi::args(setup).map_err(io(format!("writing the {engine} extension")))?,
            Engine::Codex => (codex::args(setup), Vec::new()),
        };
        let errors = Arc::new(Mutex::new(String::new()));
        let mut detached = None;
        let command = match &setup.host {
            Host::Ssh {
                destination,
                folder,
            } => {
                let id = detached::new_id();
                let line = host::command_line(folder.as_deref(), engine.name(), &args, &env);
                start_detached(destination, &id, &line).map_err(|error| Error::Failed {
                    engine,
                    message: error.to_string(),
                })?;
                let pid = Arc::new(Mutex::new(None));
                let markers = Arc::new(Markers::new(Arc::clone(&pid)));
                let command = host::ssh(destination, &detached::attach(&id, 0), forwards);
                detached = Some(Detached {
                    destination: destination.clone(),
                    id,
                    forwards: forwards.clone(),
                    markers,
                    pid,
                    unconfirmed: VecDeque::new(),
                    sent: 0,
                    gone: false,
                });
                command
            }
            Host::Local { .. } => setup.host.launch(engine.name(), &args, &env, forwards),
        };
        let markers = detached.as_ref().map(|d| Arc::clone(&d.markers));
        let remote_pid = detached.as_ref().map(|d| Arc::clone(&d.pid));
        let link = spawn(command, &errors, markers, remote_pid.clone())
            .map_err(io(format!("starting {engine}")))?;
        let pid = link.pid;
        let remote = remote_pid.map(|pid| Remote {
            host: setup.host.clone(),
            pid,
        });
        RUNNING.lock().unwrap().push(Running {
            pid,
            local: pid,
            cancelled: false,
            remote,
        });
        let session = match &setup.session {
            Session::None => None,
            Session::New(id) | Session::Resume(id) => Some(id.clone()),
        };
        let mut conversation = Conversation {
            engine,
            servers: setup
                .tools
                .iter()
                .flat_map(|t| &t.servers)
                .map(|s| s.name.clone())
                .collect(),
            session,
            check_resume: engine == Engine::Pi && matches!(setup.session, Session::Resume(_)),
            input: link.input,
            output: Output {
                reader: BufReader::new(link.stdout),
                offset: 0,
            },
            child: link.child,
            pid,
            errors,
            reader: Some(link.reader),
            detached,
            messages: 0,
            thread: String::new(),
            model: setup.model.clone(),
            effort: setup.effort.clone(),
        };
        // A detached engine: wait until the connection is up, so that a
        // connection that cannot start (a wrong host, a taken port) fails
        // here, as a local engine that cannot start does.
        if conversation.detached.is_some() {
            conversation
                .wait_connected()
                .map_err(|message| Error::Failed { engine, message })?;
        }
        if engine == Engine::Codex {
            conversation.codex_thread(setup)?;
        }
        Ok(conversation)
    }

    /// Codex: the handshake, then the thread. Codex names a new thread
    /// itself; its id becomes the session.
    fn codex_thread(&mut self, setup: &Setup) -> Result<(), Error> {
        let failed = |message: String| Error::Failed {
            engine: Engine::Codex,
            message,
        };
        self.request(&codex::initialize(), "initialize")
            .map_err(failed)?;
        let _ = self.write(&codex::initialized());
        match self.request(&codex::thread(setup), "thread") {
            Ok(result) => {
                let thread = &result["thread"];
                self.thread = thread["id"].as_str().unwrap_or_default().to_string();
                if let Some(model) = result["model"].as_str() {
                    self.model = model.to_string();
                }
                if !matches!(setup.session, Session::None) {
                    self.session = Some(self.thread.clone());
                }
                Ok(())
            }
            Err(_) if matches!(setup.session, Session::Resume(_)) => Err(Error::SessionGone),
            Err(message) => Err(failed(message)),
        }
    }

    /// Codex: sends a request and waits for its answer, skipping the
    /// notifications before it. Err: the error's message, or why there was
    /// no answer.
    fn request(&mut self, request: &Value, id: &str) -> Result<Value, String> {
        if self.write(request).is_err() {
            return Err(self.stderr());
        }
        for line in self.output.by_ref() {
            let Ok(line) = line else { break };
            let Ok(record) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if record["id"] == id && record.get("method").is_none() {
                return match record.get("error") {
                    Some(error) => Err(error["message"].as_str().unwrap_or("error").to_string()),
                    None => Ok(record["result"].clone()),
                };
            }
        }
        Err(format!("the engine quit: {}", self.stderr()))
    }

    /// The engine session's id, if it has one.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    pub fn canceller(&self) -> Canceller {
        Canceller { pid: self.pid }
    }

    /// Sends a message and waits for the answer. `progress` and `ask` work
    /// as in `run`.
    pub fn send(
        &mut self,
        message: &str,
        progress: &dyn Fn(&Activity),
        ask: &dyn Fn(&Question) -> Answer,
    ) -> Outcome {
        let servers: Vec<&str> = self.servers.iter().map(String::as_str).collect();
        let mut activity = Activity::new(self.engine, &servers);
        activity.model = self.model.clone();
        let answer = self.turn(Some(message), &mut activity, progress, ask);
        Outcome { activity, answer }
    }

    /// Asks the engine to compact its context now, as it does by itself
    /// when the context is nearly full: the engine replaces the older
    /// messages with a summary. The answer is empty, and
    /// `Activity::compacted` holds the tokens before and after. Claude Code
    /// gets `/compact`, pi its `compact` command. Codex cannot do it here.
    pub fn compact(&mut self, progress: &dyn Fn(&Activity)) -> Outcome {
        let servers: Vec<&str> = self.servers.iter().map(String::as_str).collect();
        let mut activity = Activity::new(self.engine, &servers);
        activity.model = self.model.clone();
        let answer = match self.engine {
            Engine::Codex => Err(Error::Setup("Codex cannot compact its context here".into())),
            _ => self.turn(None, &mut activity, progress, &|_| Answer::Unanswered),
        };
        Outcome { activity, answer }
    }

    /// One message, or a compaction when `message` is None.
    fn turn(
        &mut self,
        message: Option<&str>,
        activity: &mut Activity,
        progress: &dyn Fn(&Activity),
        ask: &dyn Fn(&Question) -> Answer,
    ) -> Result<String, Error> {
        let engine = self.engine;
        if std::mem::take(&mut self.check_resume) && !self.pi_has_messages() {
            return Err(if cancelled(self.pid) {
                Error::Cancelled
            } else {
                Error::SessionGone
            });
        }
        self.messages += 1;
        let command = match (engine, message) {
            (Engine::Claude, message) => {
                let content = message.unwrap_or("/compact");
                json!({ "type": "user", "message": { "role": "user", "content": content } })
            }
            (Engine::Pi, None) => json!({ "id": "compact", "type": "compact" }),
            (Engine::Pi, Some(message)) => {
                json!({ "id": format!("prompt-{}", self.messages), "type": "prompt", "message": message })
            }
            (Engine::Codex, message) => {
                let message = message.unwrap_or_default();
                codex::turn(self.effort.as_deref(), &self.thread, self.messages, message)
            }
        };
        // A failed write means the engine has quit; its output says why.
        let _ = self.write(&command);
        let mut shown = Instant::now();
        let mut steps = 0;
        while !activity.ended {
            let Some(line) = self.next_line(activity, progress) else {
                break;
            };
            let asked = {
                let mut reply = |answer: &Value| self.write(answer);
                match engine {
                    Engine::Claude => claude::record(&line, &mut reply, activity, ask),
                    Engine::Pi => pi::record(&line, &mut reply, activity, ask),
                    Engine::Codex => codex::record(&line, &mut reply, activity, ask),
                }
            };
            if asked {
                progress(activity);
            }
            if activity.line(&line)
                && (shown.elapsed() >= Duration::from_millis(100) || activity.steps.len() != steps)
            {
                progress(activity);
                shown = Instant::now();
                steps = activity.steps.len();
            }
        }
        activity.finished = Some(activity.started.elapsed());
        progress(activity);
        if !activity.ended {
            return Err(self.ended(activity).unwrap_or_else(|| Error::NoAnswer {
                engine,
                stderr: self.stderr(),
            }));
        }
        if cancelled(self.pid) {
            return Err(Error::Cancelled);
        }
        if let Some(message) = activity.error.clone() {
            if engine == Engine::Claude && message.starts_with("No conversation found") {
                return Err(Error::SessionGone);
            }
            return Err(Error::Failed { engine, message });
        }
        activity.answer.clone().ok_or_else(|| Error::NoAnswer {
            engine,
            stderr: self.stderr(),
        })
    }

    /// The error of an engine that stopped without ending the message:
    /// cancelled, or quit. None if it still runs.
    fn ended(&mut self, activity: &Activity) -> Option<Error> {
        if cancelled(self.pid) {
            return Some(Error::Cancelled);
        }
        self.input.take();
        let mut status = self.child.wait().ok()?;
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let stderr = self.stderr();
        if let Some(d) = &self.detached {
            if d.gone {
                return Some(Error::Failed {
                    engine: self.engine,
                    message: format!(
                        "the engine's process on {} is gone; send the message again",
                        d.destination
                    ),
                });
            }
            // The connection ends well; the engine's own status counts.
            if d.markers.exit.lock().unwrap().is_some_and(|code| code == 0) {
                status = ExitStatus::default();
            } else {
                status = failed_status();
            }
        }
        Some(match &activity.error {
            Some(message) => Error::Failed {
                engine: self.engine,
                message: message.clone(),
            },
            None if !status.success() => Error::Failed {
                engine: self.engine,
                message: stderr,
            },
            None => Error::NoAnswer {
                engine: self.engine,
                stderr,
            },
        })
    }

    /// pi: whether the resumed session has messages. pi creates a missing
    /// session silently, and then the model would lack the history.
    fn pi_has_messages(&mut self) -> bool {
        if self
            .write(&json!({ "id": "state", "type": "get_state" }))
            .is_err()
        {
            return false;
        }
        for line in self.output.by_ref() {
            let Ok(line) = line else { break };
            let Ok(record) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if record["type"] == "response" && record["id"] == "state" {
                return record["data"]["messageCount"].as_u64().unwrap_or(0) > 0;
            }
        }
        false
    }

    fn write(&mut self, command: &Value) -> io::Result<()> {
        let line = command.to_string();
        let written = match self.input.as_mut() {
            Some(stdin) => writeln!(stdin, "{line}"),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        };
        // A detached engine keeps each line until the remote side confirms
        // it, and sends it again after a dropped connection. A failed
        // write is no failure there.
        if let Some(d) = self.detached.as_mut() {
            d.prune();
            d.sent += line.len() as u64 + 1;
            d.unconfirmed.push_back((d.sent, line));
            return Ok(());
        }
        written
    }

    /// The next line of the engine's output. A detached engine's dropped
    /// connection is not the end: connect again, and read on from where it
    /// stopped. None at the real end: the engine quit, or the program
    /// cancelled.
    fn next_line(
        &mut self,
        activity: &mut Activity,
        progress: &dyn Fn(&Activity),
    ) -> Option<String> {
        loop {
            if let Some(Ok(line)) = self.output.next() {
                return Some(line);
            }
            let d = self.detached.as_ref()?;
            if cancelled(self.pid) || d.markers.exit.lock().unwrap().is_some() {
                return None;
            }
            if !self.reconnect(activity, progress) {
                return None;
            }
        }
    }

    /// Connects to the detached engine again, until it works or the
    /// program cancels. `Activity::reconnecting` counts the attempts, for
    /// the program to show. False when it cannot go on: cancelled, or the
    /// run is gone.
    fn reconnect(&mut self, activity: &mut Activity, progress: &dyn Fn(&Activity)) -> bool {
        self.drop_connection();
        let mut attempt = 0;
        loop {
            attempt += 1;
            activity.reconnecting = Some(attempt);
            progress(activity);
            let wait = Instant::now();
            while wait.elapsed() < backoff(attempt) {
                if cancelled(self.pid) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            match self.connect() {
                Ok(()) => {
                    activity.reconnecting = None;
                    progress(activity);
                    return true;
                }
                Err(Retry::Gone) => {
                    if let Some(d) = self.detached.as_mut() {
                        d.gone = true;
                    }
                    return false;
                }
                Err(Retry::Later) => {}
            }
        }
    }

    /// Ends the current connection to a detached engine, which goes on.
    fn drop_connection(&mut self) {
        self.input.take();
        let local = self.child.id();
        signal_group(local, "KILL");
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }

    /// One attempt to connect to the detached engine: read its output on
    /// from the offset, and send again what its input does not have yet.
    fn connect(&mut self) -> Result<(), Retry> {
        let d = self.detached.as_mut().expect("a detached engine");
        let markers = Arc::new(Markers::new(Arc::clone(&d.pid)));
        let command = host::ssh(
            &d.destination,
            &detached::attach(&d.id, self.output.offset),
            &d.forwards,
        );
        let before = self.errors.lock().unwrap().len();
        let link = spawn(command, &self.errors, Some(Arc::clone(&markers)), None)
            .map_err(|_| Retry::Later)?;
        d.markers = markers;
        set_local(self.pid, link.pid);
        self.child = link.child;
        self.input = link.input;
        self.output = Output {
            reader: BufReader::new(link.stdout),
            offset: self.output.offset,
        };
        self.reader = Some(link.reader);
        if let Err(message) = self.wait_connected() {
            let code = self.child.try_wait().ok().flatten().and_then(|s| s.code());
            self.drop_connection();
            if code == Some(3) {
                return Err(Retry::Gone);
            }
            // A dropped connection may still hold a forwarded port on the
            // remote side. Free it for the next attempt.
            let errors = self.errors.lock().unwrap();
            let new = errors.get(before..).unwrap_or_default();
            if new.contains("port forwarding failed") || message.contains("port forwarding failed")
            {
                drop(errors);
                self.free_ports();
            }
            return Err(Retry::Later);
        }
        // Send again what the remote input does not have yet: whole lines,
        // and the rest of a line that the drop cut off.
        let d = self.detached.as_mut().expect("a detached engine");
        let size = d.markers.size.lock().unwrap().unwrap_or(0);
        d.markers.confirmed.fetch_max(size, Ordering::SeqCst);
        d.prune();
        let again: Vec<Vec<u8>> = d
            .unconfirmed
            .iter()
            .map(|(end, line)| {
                let mut bytes = line.clone().into_bytes();
                bytes.push(b'\n');
                let start = end - bytes.len() as u64;
                let skip = size.saturating_sub(start) as usize;
                bytes[skip.min(bytes.len())..].to_vec()
            })
            .collect();
        if let Some(stdin) = self.input.as_mut() {
            for bytes in again {
                let _ = stdin.write_all(&bytes);
            }
            let _ = stdin.flush();
        }
        Ok(())
    }

    /// Waits until the connection to the detached engine reports the size
    /// of its input: then it is up. Err: why it ended first.
    fn wait_connected(&mut self) -> Result<(), String> {
        let started = Instant::now();
        loop {
            let d = self.detached.as_ref().expect("a detached engine");
            if d.markers.size.lock().unwrap().is_some() {
                return Ok(());
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                if let Some(reader) = self.reader.take() {
                    let _ = reader.join();
                }
                let stderr = self.stderr();
                return Err(if stderr.is_empty() {
                    format!("ssh ended: {status}")
                } else {
                    stderr
                });
            }
            if started.elapsed() > Duration::from_secs(30) {
                return Err("no connection within 30 seconds".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Frees the remote ports of the forwards, which a dropped connection
    /// may still hold there.
    fn free_ports(&self) {
        let Some(d) = &self.detached else { return };
        for f in &d.forwards {
            let _ = host::ssh(&d.destination, &detached::free_port(f.remote), &[])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    fn stderr(&self) -> String {
        self.errors.lock().unwrap().trim().to_string()
    }

    /// Ends the conversation: closes the engine's input, so that it quits,
    /// and waits for it.
    pub fn close(self) {
        let _ = self.finish();
    }

    /// The exit status, the error output, and whether it was cancelled.
    fn finish(mut self) -> (io::Result<ExitStatus>, String, bool) {
        if let Some(d) = self.detached.take() {
            // The engine waits for its next message there: stop it, and
            // the connection ends with it.
            let _ = host::ssh(&d.destination, &detached::close(&d.id), &[])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let exited = d.markers.exit.lock().unwrap().unwrap_or(0);
            self.drop_connection();
            let status = if exited == 0 || d.markers.exit.lock().unwrap().is_none() {
                ExitStatus::default()
            } else {
                failed_status()
            };
            return (Ok(status), self.stderr(), cancelled(self.pid));
        }
        self.input.take();
        let status = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        (status, self.stderr(), cancelled(self.pid))
    }
}

/// Why connecting to a detached engine did not work.
enum Retry {
    /// Try again later: no network, say.
    Later,
    /// The run is gone.
    Gone,
}

/// An exit status that says the engine failed.
fn failed_status() -> ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(1 << 8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(1)
    }
}

impl Drop for Conversation {
    /// A conversation that is dropped without `close` may be in the middle
    /// of a message: stop the engine, so that nothing runs on unseen.
    fn drop(&mut self) {
        // A detached engine outlives the connection: stop it there, from
        // another thread, so that dropping does not wait for the network.
        if let Some(d) = self.detached.take() {
            std::thread::spawn(move || {
                let _ = host::ssh(&d.destination, &detached::close(&d.id), &[])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            });
        }
        let mut stopped = cancelled(self.pid);
        if self.input.is_some() || self.reader.is_some() {
            self.input.take();
            if matches!(self.child.try_wait(), Ok(None)) {
                cancel(self.pid);
                stopped = true;
                let _ = self.child.wait();
            }
        }
        let remote = {
            let mut running = RUNNING.lock().unwrap();
            let remote = running
                .iter()
                .find(|r| r.pid == self.pid)
                .and_then(|r| r.remote.clone());
            running.retain(|r| r.pid != self.pid);
            remote
        };
        // `cancel` stops a remote engine from another thread, and the
        // program may exit before that thread runs. Stop it here as well.
        if let (true, Some(remote)) = (stopped, remote) {
            remote.signal("TERM");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids() {
        let a = new_session_id();
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert!("89ab".contains(&a[19..20]), "{a}");
        assert_ne!(a, new_session_id());
    }
}
