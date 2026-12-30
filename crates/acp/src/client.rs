//! One agent and one conversation, driven by the caller's own loop: every method returns at once,
//! and what happened is read with [`Client::poll`].

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::lines::{Line, LineFault};
use crate::message::{
    AgentRequest, AuthMethod, ClientInfo, ContentBlock, Incoming, InitializeReply, LevelChoice, McpServer, ModelChoice, ModelSource, Notification,
    PROTOCOL_VERSION, PermissionOption, PermissionRequest, PlanEntry, SessionUpdate, StopReason, ToolCall, cancel_params, initialize_params,
    is_auth_required, not_served, notification, permission_outcome, prompt_params, request, response, session_id, session_new_params,
};
use crate::process::{FromAgent, Process, Wake};
use crate::program::Program;

/// The most messages one [`Client::poll`] handles, so that it returns under a flood.
const MESSAGES_PER_POLL: usize = 256;
/// The most permission questions open at once; one more is answered as cancelled.
const MAX_OPEN_QUESTIONS: usize = 32;
/// How long after the agent's process ended its last lines are still waited for. A child it left
/// behind can hold the pipes open for good.
const DRAIN: Duration = Duration::from_millis(500);

/// How long each thing may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// `initialize` and `session/new`, each.
    pub start: Duration,
    /// A change of model.
    pub answer: Duration,
    /// `authenticate`, which may wait for the user in a browser.
    pub sign_in: Duration,
    /// A running turn in which the agent writes nothing and no question is open.
    pub silence: Duration,
    /// The end of a turn after [`Client::cancel`]; an agent that has not stopped by then is ended.
    pub cancel: Duration,
    /// Between closing the agent's input and ending its process tree.
    pub grace: Duration,
    /// The longest dropping the client waits for the end.
    pub end: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            start: Duration::from_secs(60),
            answer: Duration::from_secs(30),
            sign_in: Duration::from_secs(300),
            silence: Duration::from_secs(600),
            cancel: Duration::from_secs(5),
            grace: Duration::from_secs(1),
            end: Duration::from_secs(3),
        }
    }
}

/// What the client is started with.
#[derive(Clone)]
pub struct Options {
    /// Who the client says it is.
    pub client: ClientInfo,
    /// The folder the agent is started in and told to work in; a full path, best empty.
    pub cwd: PathBuf,
    /// The MCP servers the agent is to start: the only way it reaches the app.
    pub mcp_servers: Vec<McpServer>,
    /// Said to the agent as part of its system prompt, where it takes one. Empty says nothing.
    pub system_note: String,
    /// A folder the agent may read with its own tools, and nothing else of the file system.
    /// Claude Code's Read is opened for it; without one it reads nothing.
    pub readable: Option<PathBuf>,
    /// Environment variables the agent does not get.
    pub env_remove: Vec<String>,
    pub limits: Limits,
    /// Called from another thread when there is something to poll.
    pub wake: Option<Wake>,
}

impl Options {
    pub fn new(client: ClientInfo, cwd: impl Into<PathBuf>) -> Self {
        Self {
            client,
            cwd: cwd.into(),
            mcp_servers: Vec::new(),
            system_note: String::new(),
            readable: None,
            env_remove: Vec::new(),
            limits: Limits::default(),
            wake: None,
        }
    }

    /// Call `wake` from another thread when there is something to poll. Limits and a dead agent
    /// are noticed only in [`Client::poll`], so a caller still polls now and then while waiting.
    pub fn with_wake(mut self, wake: impl Fn() + Send + Sync + 'static) -> Self {
        self.wake = Some(Arc::new(wake));
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Starting,
    Ready,
    /// A turn is running.
    Working,
    SignInNeeded {
        methods: Vec<AuthMethod>,
    },
    Failed {
        why: Failure,
    },
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub cause: Cause,
    /// The end of what the agent wrote on standard error, at most 64 KiB.
    pub stderr: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    /// The program could not be started.
    Start(String),
    /// The agent's process ended by itself; `None` when a signal ended it.
    Exited(Option<i32>),
    /// A request that got no answer within its limit.
    NoAnswer(&'static str),
    Refused {
        method: &'static str,
        message: String,
    },
    Protocol(String),
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start(why) => write!(f, "the agent could not be started: {why}"),
            Self::Exited(Some(code)) => write!(f, "the agent ended with code {code}"),
            Self::Exited(None) => write!(f, "the agent was ended by a signal"),
            Self::NoAnswer(method) => write!(f, "the agent did not answer {method}"),
            Self::Refused { method, message } => write!(f, "the agent refused {method}: {message}"),
            Self::Protocol(why) => write!(f, "{why}"),
        }
    }
}

/// The agent's own name and version, and whether it takes pictures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentInfo {
    pub name: String,
    pub version: String,
    pub images: bool,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    State(State),
    Models(ModelChoice),
    /// The levels of thinking changed, or the one in use; `None` when the model has none.
    Levels(Option<LevelChoice>),
    /// A piece of the agent's answer.
    Message(ContentBlock),
    Thought(ContentBlock),
    ToolCall(ToolCall),
    ToolCallUpdate(ToolCall),
    Plan(Vec<PlanEntry>),
    /// A question; answer with [`Client::answer_permission`] and `key`.
    Permission {
        key: u64,
        call: ToolCall,
        options: Vec<PermissionOption>,
    },
    TurnEnded(TurnEnd),
    /// A request failed and the agent goes on.
    Error {
        method: &'static str,
        message: String,
    },
    /// A line of the agent's output that could not be read.
    BadLine {
        line: u64,
        fault: LineFault,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnEnd {
    Stopped(StopReason),
    Error(String),
    SignInNeeded,
}

/// Why a method of [`Client`] did nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    NotReady,
    NoImages,
    UnknownModel,
    UnknownLevel,
    UnknownPermission,
    UnknownOption,
    UnknownMethod,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotReady => "the agent is not ready for this",
            Self::NoImages => "the agent takes no pictures",
            Self::UnknownModel => "the agent offers no such model",
            Self::UnknownLevel => "the agent offers no such level",
            Self::UnknownPermission => "that question is no longer open",
            Self::UnknownOption => "the question has no such answer",
            Self::UnknownMethod => "the agent offers no such way to sign in",
        })
    }
}

impl std::error::Error for Refused {}

/// A request of the client that waits for its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Initialize,
    Authenticate,
    NewSession,
    Prompt,
    SetModel { model: String, method: &'static str },
    SetLevel { level: String },
}

impl Call {
    fn method(&self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Authenticate => "authenticate",
            Self::NewSession => "session/new",
            Self::Prompt => "session/prompt",
            Self::SetModel { method, .. } => method,
            Self::SetLevel { .. } => "session/set_config_option",
        }
    }
}

struct Pending {
    id: u64,
    call: Call,
    sent: Instant,
}

/// A permission question of the agent that waits for the caller.
struct Question {
    key: u64,
    id: Value,
    options: Vec<String>,
}

/// An agent and one conversation with it.
pub struct Client {
    process: Option<Process>,
    options: Options,
    state: State,
    events: Vec<Event>,
    pending: Vec<Pending>,
    next_id: u64,
    agent: Option<InitializeReply>,
    session: Option<String>,
    models: Option<ModelChoice>,
    levels: Option<LevelChoice>,
    questions: Vec<Question>,
    next_key: u64,
    /// When the agent last wrote a line, or the user last did something it waits for.
    heard: Instant,
    cancelled_at: Option<Instant>,
    output_closed: bool,
    gone_since: Option<Instant>,
}

impl Client {
    /// Start the program and the handshake. Never fails: a program that cannot be started gives a
    /// client in [`State::Failed`].
    pub fn start(program: Program, options: Options) -> Self {
        let mut client = Self {
            process: None,
            options,
            state: State::Starting,
            events: vec![Event::State(State::Starting)],
            pending: Vec::new(),
            next_id: 0,
            agent: None,
            session: None,
            models: None,
            levels: None,
            questions: Vec::new(),
            next_key: 0,
            heard: Instant::now(),
            cancelled_at: None,
            output_closed: false,
            gone_since: None,
        };
        match Process::spawn(&program, &client.options) {
            Ok(process) => {
                client.process = Some(process);
                let params = initialize_params(&client.options.client);
                client.ask(Call::Initialize, params);
            }
            Err(why) => client.fail(Cause::Start(why)),
        }
        client
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// The agent, once it has answered the handshake.
    pub fn agent(&self) -> Option<AgentInfo> {
        self.agent.as_ref().map(|agent| AgentInfo { name: agent.name.clone(), version: agent.version.clone(), images: agent.images })
    }

    pub fn models(&self) -> Option<&ModelChoice> {
        self.models.as_ref()
    }

    /// How long the agent can think, when it names levels for the model in use.
    pub fn levels(&self) -> Option<&LevelChoice> {
        self.levels.as_ref()
    }

    /// Read what the agent wrote and check the limits. Never blocks.
    pub fn poll(&mut self) -> Vec<Event> {
        self.read();
        self.watch_exit();
        self.watch_limits();
        std::mem::take(&mut self.events)
    }

    /// Start a turn with a text and PNG pictures.
    pub fn prompt(&mut self, text: &str, images: &[Vec<u8>]) -> Result<(), Refused> {
        let (State::Ready, Some(session)) = (&self.state, &self.session) else { return Err(Refused::NotReady) };
        if !images.is_empty() && !self.agent.as_ref().is_some_and(|agent| agent.images) {
            return Err(Refused::NoImages);
        }
        let params = prompt_params(session, text, images);
        self.ask(Call::Prompt, params);
        self.heard = Instant::now();
        self.set_state(State::Working);
        Ok(())
    }

    /// Ask the agent to stop the running turn; its open questions are answered as cancelled.
    pub fn cancel(&mut self) {
        if self.state != State::Working || self.cancelled_at.is_some() {
            return;
        }
        self.drop_questions();
        if let Some(session) = &self.session {
            let message = notification("session/cancel", cancel_params(session));
            self.send(&message);
        }
        self.cancelled_at = Some(Instant::now());
    }

    /// Answer a question with one of its options, or `None` for no answer (cancelled).
    pub fn answer_permission(&mut self, key: u64, option: Option<&str>) -> Result<(), Refused> {
        let at = self.questions.iter().position(|question| question.key == key).ok_or(Refused::UnknownPermission)?;
        let known = |question: &Question| option.is_none_or(|chosen| question.options.iter().any(|id| id == chosen));
        if !self.questions.get(at).is_some_and(known) {
            return Err(Refused::UnknownOption);
        }
        let question = self.questions.remove(at);
        self.send(&response(&question.id, permission_outcome(option)));
        self.heard = Instant::now();
        Ok(())
    }

    /// Use another model of [`Client::models`].
    pub fn set_model(&mut self, model: &str) -> Result<(), Refused> {
        let (State::Ready, Some(session)) = (&self.state, &self.session) else { return Err(Refused::NotReady) };
        let choice = self.models.as_ref().filter(|choice| choice.models.iter().any(|known| known.id == model)).ok_or(Refused::UnknownModel)?;
        let (method, params) = match &choice.source {
            ModelSource::Config(config) => ("session/set_config_option", json!({"sessionId": session, "configId": config, "value": model})),
            ModelSource::SetModel => ("session/set_model", json!({"sessionId": session, "modelId": model})),
        };
        self.ask(Call::SetModel { model: model.to_string(), method }, params);
        Ok(())
    }

    /// Think as long as another level of [`Client::levels`] says. Another model can have other
    /// levels, or none, and can start at the agent's own: look at them again after
    /// [`Event::Levels`] and [`Event::Models`].
    pub fn set_level(&mut self, level: &str) -> Result<(), Refused> {
        let (State::Ready, Some(session)) = (&self.state, &self.session) else { return Err(Refused::NotReady) };
        let choice = self.levels.as_ref().filter(|choice| choice.levels.iter().any(|known| known.id == level)).ok_or(Refused::UnknownLevel)?;
        let params = json!({"sessionId": session, "configId": choice.option, "value": level});
        self.ask(Call::SetLevel { level: level.to_string() }, params);
        Ok(())
    }

    /// Whether a model or a level that was set still waits for the agent's answer. An agent may
    /// work on two requests at once: a prompt meant for the new one is sent once this is false.
    pub fn settling(&self) -> bool {
        self.pending.iter().any(|pending| matches!(pending.call, Call::SetModel { .. } | Call::SetLevel { .. }))
    }

    /// Sign in the way `method` of [`State::SignInNeeded`] offers. This is for the agent's own way;
    /// after a command in a terminal or a new variable, close and start again.
    pub fn authenticate(&mut self, method: &str) -> Result<(), Refused> {
        let State::SignInNeeded { methods } = &self.state else { return Err(Refused::NotReady) };
        if !methods.iter().any(|offered| offered.id == method) {
            return Err(Refused::UnknownMethod);
        }
        if self.pending.iter().any(|pending| pending.call == Call::Authenticate) {
            return Err(Refused::NotReady);
        }
        self.ask(Call::Authenticate, json!({"methodId": method}));
        Ok(())
    }

    /// End the agent: its input is closed and, after the grace time, its process tree ended. Does
    /// not wait; dropping the client does.
    pub fn close(&mut self) {
        if self.state == State::Closed {
            return;
        }
        self.cancel();
        self.forget();
        self.set_state(State::Closed);
    }

    /// End the process and drop everything that waits on it.
    fn forget(&mut self) {
        if let Some(process) = &mut self.process {
            process.end();
        }
        self.pending.clear();
        self.questions.clear();
        self.cancelled_at = None;
    }

    fn fail(&mut self, cause: Cause) {
        let stderr = self.process.as_ref().map(Process::stderr).unwrap_or_default();
        self.forget();
        self.set_state(State::Failed { why: Failure { cause, stderr } });
    }

    fn ended(&self) -> bool {
        matches!(self.state, State::Failed { .. } | State::Closed)
    }

    fn set_state(&mut self, state: State) {
        if self.state != state {
            self.state = state.clone();
            self.events.push(Event::State(state));
        }
    }

    fn send(&self, message: &Value) {
        if let Some(process) = &self.process {
            // A process that no longer takes messages is noticed by `watch_exit`.
            let _ = process.send(message);
        }
    }

    fn ask(&mut self, call: Call, params: Value) {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&request(id, call.method(), params));
        self.pending.push(Pending { id, call, sent: Instant::now() });
    }

    fn read(&mut self) {
        for _ in 0..MESSAGES_PER_POLL {
            let Some(from) = self.process.as_ref().and_then(Process::receive) else { return };
            match from {
                FromAgent::Line(Line::Message { value, .. }) => {
                    self.heard = Instant::now();
                    self.handle(Incoming::parse(value));
                }
                FromAgent::Line(Line::Bad { number, fault }) => {
                    self.heard = Instant::now();
                    self.events.push(Event::BadLine { line: number, fault });
                }
                FromAgent::Ended => self.output_closed = true,
            }
        }
    }

    /// Notice an agent that ended or closed its output, once its last words are in.
    fn watch_exit(&mut self) {
        if self.ended() {
            return;
        }
        let Some(process) = &mut self.process else { return };
        let exit = process.exit();
        if exit.is_none() && !self.output_closed {
            return;
        }
        let drained = self.output_closed && process.stderr_done();
        let since = *self.gone_since.get_or_insert_with(Instant::now);
        if since.elapsed() < DRAIN && !(exit.is_some() && drained) {
            return;
        }
        match exit {
            Some(code) => {
                let stderr = process.stderr();
                process.leader_ended();
                self.forget();
                self.set_state(State::Failed { why: Failure { cause: Cause::Exited(code), stderr } });
            }
            None => self.fail(Cause::Protocol("the agent closed its output".to_string())),
        }
    }

    fn watch_limits(&mut self) {
        if self.ended() {
            return;
        }
        let limits = self.options.limits;
        if self.cancelled_at.is_some_and(|at| at.elapsed() >= limits.cancel) {
            return self.fail(Cause::NoAnswer("session/cancel"));
        }
        let Some(at) = self.pending.iter().position(|pending| self.is_late(pending)) else { return };
        let call = self.pending.remove(at).call;
        let method = call.method();
        match call {
            Call::Initialize | Call::NewSession | Call::Prompt => self.fail(Cause::NoAnswer(method)),
            Call::Authenticate | Call::SetModel { .. } | Call::SetLevel { .. } => {
                self.events.push(Event::Error { method, message: "no answer".to_string() });
            }
        }
    }

    fn is_late(&self, pending: &Pending) -> bool {
        let limits = &self.options.limits;
        let waited = pending.sent.elapsed();
        match pending.call {
            Call::Initialize | Call::NewSession => waited >= limits.start,
            Call::Authenticate => waited >= limits.sign_in,
            Call::SetModel { .. } | Call::SetLevel { .. } => waited >= limits.answer,
            Call::Prompt => self.questions.is_empty() && waited >= limits.silence && self.heard.elapsed() >= limits.silence,
        }
    }

    fn handle(&mut self, incoming: Incoming) {
        match incoming {
            Incoming::Response { id, result } => self.answered(id, result),
            Incoming::Request { id, request } => self.asked(id, request),
            Incoming::Notification(Notification::Update { session, update }) if self.session.as_ref() == Some(&session) => self.updated(update),
            // Another session's update, or something the client does not use.
            Incoming::Notification(_) | Incoming::Other => {}
        }
    }

    fn answered(&mut self, id: u64, result: Result<Value, craft_jsonrpc::RpcError>) {
        let Some(at) = self.pending.iter().position(|pending| pending.id == id) else { return };
        let call = self.pending.remove(at).call;
        match result {
            Ok(result) => self.succeeded(call, &result),
            Err(error) => self.refused(call, error),
        }
    }

    fn succeeded(&mut self, call: Call, result: &Value) {
        match call {
            Call::Initialize => self.initialized(result),
            Call::Authenticate => {
                self.set_state(State::Starting);
                self.new_session();
            }
            Call::NewSession => self.session_made(result),
            Call::Prompt => self.turn_ended(TurnEnd::Stopped(StopReason::parse(result)), State::Ready),
            Call::SetModel { model, .. } => self.model_set(model, result),
            Call::SetLevel { level } => self.level_set(level, result),
        }
    }

    fn refused(&mut self, call: Call, error: craft_jsonrpc::RpcError) {
        let method = call.method();
        let message = error.message.clone();
        match call {
            Call::NewSession | Call::Prompt if is_auth_required(&error) => {
                let methods = self.agent.as_ref().map(|agent| agent.auth_methods.clone()).unwrap_or_default();
                let next = State::SignInNeeded { methods };
                if call == Call::Prompt {
                    self.turn_ended(TurnEnd::SignInNeeded, next);
                } else {
                    self.set_state(next);
                }
            }
            Call::Prompt => self.turn_ended(TurnEnd::Error(message), State::Ready),
            Call::Initialize | Call::NewSession => self.fail(Cause::Refused { method, message }),
            Call::Authenticate | Call::SetModel { .. } | Call::SetLevel { .. } => self.events.push(Event::Error { method, message }),
        }
    }

    fn initialized(&mut self, result: &Value) {
        let agent = InitializeReply::parse(result);
        if let Some(version) = agent.protocol
            && version != PROTOCOL_VERSION
        {
            let why = format!("the agent speaks protocol version {version}, not {PROTOCOL_VERSION}");
            return self.fail(Cause::Protocol(why));
        }
        self.agent = Some(agent);
        self.new_session();
    }

    fn new_session(&mut self) {
        let Some(agent) = &self.agent else { return };
        let params =
            session_new_params(&self.options.cwd, &self.options.mcp_servers, &self.options.system_note, self.options.readable.as_deref(), agent);
        self.ask(Call::NewSession, params);
    }

    fn session_made(&mut self, result: &Value) {
        let Some(session) = session_id(result) else {
            return self.fail(Cause::Protocol("session/new gave no session id".to_string()));
        };
        self.session = Some(session);
        if let Some(choice) = ModelChoice::parse(result) {
            self.set_models(choice);
        }
        self.read_levels(result);
        self.set_state(State::Ready);
    }

    fn turn_ended(&mut self, end: TurnEnd, next: State) {
        self.cancelled_at = None;
        self.drop_questions();
        self.events.push(Event::TurnEnded(end));
        self.set_state(next);
    }

    /// Answer every open question as cancelled.
    fn drop_questions(&mut self) {
        for question in std::mem::take(&mut self.questions) {
            self.send(&response(&question.id, permission_outcome(None)));
        }
    }

    fn model_set(&mut self, model: String, result: &Value) {
        if let Some(choice) = ModelChoice::parse(result) {
            self.set_models(choice);
        } else if let Some(mut choice) = self.models.clone() {
            choice.current = model;
            self.set_models(choice);
        }
        self.read_levels(result);
    }

    fn level_set(&mut self, level: String, result: &Value) {
        if let Some(choice) = ModelChoice::parse(result) {
            self.set_models(choice);
        }
        if !self.read_levels(result)
            && let Some(mut choice) = self.levels.clone()
        {
            choice.current = level;
            self.set_levels(Some(choice));
        }
    }

    /// Take the levels an answer names; false when it says nothing of them.
    fn read_levels(&mut self, result: &Value) -> bool {
        let Some(choice) = LevelChoice::parse(result) else { return false };
        self.set_levels(choice);
        true
    }

    fn set_levels(&mut self, choice: Option<LevelChoice>) {
        if self.levels != choice {
            self.levels.clone_from(&choice);
            self.events.push(Event::Levels(choice));
        }
    }

    fn set_models(&mut self, choice: ModelChoice) {
        if self.models.as_ref() != Some(&choice) {
            self.models = Some(choice.clone());
            self.events.push(Event::Models(choice));
        }
    }

    fn asked(&mut self, id: Value, request: AgentRequest) {
        match request {
            AgentRequest::Permission(permission) => self.permission_asked(id, permission),
            AgentRequest::Other { method } => self.send(&not_served(&id, &method)),
        }
    }

    fn permission_asked(&mut self, id: Value, permission: PermissionRequest) {
        let ours = self.session.as_ref() == Some(&permission.session);
        let open = self.state == State::Working && self.cancelled_at.is_none() && self.questions.len() < MAX_OPEN_QUESTIONS;
        if !ours || !open {
            return self.send(&response(&id, permission_outcome(None)));
        }
        let key = self.next_key;
        self.next_key += 1;
        let options = permission.options.iter().map(|option| option.id.clone()).collect();
        self.questions.push(Question { key, id, options });
        self.events.push(Event::Permission { key, call: permission.call, options: permission.options });
    }

    fn updated(&mut self, update: SessionUpdate) {
        let event = match update {
            SessionUpdate::MessageChunk(block) => Event::Message(block),
            SessionUpdate::ThoughtChunk(block) => Event::Thought(block),
            SessionUpdate::ToolCall(call) => Event::ToolCall(call),
            SessionUpdate::ToolCallUpdate(call) => Event::ToolCallUpdate(call),
            SessionUpdate::Plan(entries) => Event::Plan(entries),
            SessionUpdate::ConfigOptions(options) => {
                if let Some(choice) = ModelChoice::of_config(&options) {
                    self.set_models(choice);
                }
                self.set_levels(LevelChoice::of_config(&options));
                return;
            }
            SessionUpdate::Other(_) => return,
        };
        self.events.push(event);
    }
}
