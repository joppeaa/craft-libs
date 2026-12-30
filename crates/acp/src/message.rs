//! The wire format: what the client sends and what it reads, as typed values with bounds. Fields it
//! does not know are ignored; kinds it does not know are kept as `Other`. Names and shapes follow
//! the protocol's published schema (version 1), plus the few older or agent-specific ones named at
//! their place.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

pub const PROTOCOL_VERSION: u64 = 1;
/// JSON-RPC's "method not found": the answer to any request the client does not serve.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// The protocol's "authentication required".
pub const AUTH_REQUIRED: i64 = -32000;

const MAX_ID_BYTES: usize = 1024;
const MAX_TITLE_CHARS: usize = 500;
const MAX_TEXT_CHARS: usize = 1_000_000;
const MAX_OUTPUT_CHARS: usize = 4_000;
const MAX_AUTH_METHODS: usize = 32;
const MAX_OPTIONS: usize = 16;
const MAX_PLAN_ENTRIES: usize = 200;
const MAX_CONTENT: usize = 32;
const MAX_CONFIG_OPTIONS: usize = 64;
const MAX_VALUES: usize = 256;

/// Claude Code's own tools that are closed: the agent works through the MCP servers it is given.
const CLAUDE_DISALLOWED_TOOLS: [&str; 13] =
    ["Bash", "BashOutput", "KillShell", "MultiEdit", "NotebookEdit", "WebFetch", "WebSearch", "Task", "Read", "Glob", "Grep", "Write", "Edit"];
/// The only built-in tool left, so that an agent in plan mode can ask to leave it.
const CLAUDE_TOOLS: [&str; 1] = ["ExitPlanMode"];

/// Who the client says it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientInfo {
    pub name: String,
    pub title: String,
    pub version: String,
}

/// An MCP server the agent is to start, over standard input and output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServer {
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// The error answer to a request the client does not serve: any file or terminal request among them.
pub fn not_served(id: &Value, method: &str) -> Value {
    let error = craft_jsonrpc::RpcError::new(METHOD_NOT_FOUND, format!("the client does not serve {}", clipped(method, MAX_TITLE_CHARS)));
    craft_jsonrpc::error_response(id.clone(), error)
}

/// `initialize`: protocol version 1, no file system and no terminal.
pub fn initialize_params(client: &ClientInfo) -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientCapabilities": {
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            // Only says that the user can run a sign-in command in their own terminal.
            "auth": {"terminal": true},
            "_meta": {"terminal-auth": true},
        },
        "clientInfo": {"name": client.name, "title": client.title, "version": client.version},
    })
}

/// `session/new`. The system note goes where the agent takes one: the standard `systemPrompt` when
/// the agent offers it, the Claude adapter's append field, and Antigravity's field when offered.
/// Claude Code's options close its built-in tools and take only the given MCP servers; with a
/// `readable` folder its Read tool is open, allowed for that folder alone. It keeps no transcript of
/// the session, which nothing here takes up again, and runs no hook of the user's or of a plugin's,
/// which are commands on the computer; their model and sign-in stay. Other agents ignore `_meta`.
pub fn session_new_params(cwd: &Path, servers: &[McpServer], note: &str, readable: Option<&Path>, agent: &InitializeReply) -> Value {
    let servers: Vec<Value> = servers.iter().map(server_value).collect();
    let mut meta = Map::new();
    let mut tools: Vec<&str> = CLAUDE_TOOLS.to_vec();
    let mut closed: Vec<&str> = CLAUDE_DISALLOWED_TOOLS.to_vec();
    let mut options = json!({
        "allowDangerouslySkipPermissions": false,
        "strictMcpConfig": true,
        "persistSession": false,
        "settings": {"disableAllHooks": true},
    });
    if let Some(folder) = readable {
        tools.push("Read");
        closed.retain(|tool| *tool != "Read");
        options["allowedTools"] = json!([read_rule(folder)]);
    }
    options["tools"] = json!(tools);
    options["disallowedTools"] = json!(closed);
    meta.insert("claudeCode".to_string(), json!({"options": options}));
    let mut params = Map::new();
    params.insert("cwd".to_string(), json!(cwd.to_string_lossy()));
    params.insert("mcpServers".to_string(), Value::Array(servers));
    if !note.is_empty() {
        meta.insert("systemPrompt".to_string(), json!({"append": note}));
        if agent.antigravity_prompt {
            meta.insert("antigravity".to_string(), json!({"systemPrompt": {"append": note}}));
        }
        if agent.system_prompt {
            params.insert("systemPrompt".to_string(), json!({"mode": "append", "content": [{"type": "text", "text": note}]}));
        }
    }
    params.insert("_meta".to_string(), Value::Object(meta));
    Value::Object(params)
}

/// Claude Code's permission rule that allows Read for what lies in `folder` alone. A rule that
/// starts with `//` is from the root of the file system, and `C:\a` is written `//c/a` there.
fn read_rule(folder: &Path) -> String {
    let path = folder.to_string_lossy().replace('\\', "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    let path = match path.split_once(':') {
        Some((drive, rest)) if drive.len() == 1 => format!("{}{rest}", drive.to_ascii_lowercase()),
        _ => path.to_string(),
    };
    format!("Read(//{}/**)", path.trim_matches('/'))
}

fn server_value(server: &McpServer) -> Value {
    let env: Vec<Value> = server.env.iter().map(|(name, value)| json!({"name": name, "value": value})).collect();
    json!({"name": server.name, "command": server.command.to_string_lossy(), "args": server.args, "env": env})
}

/// `session/prompt`: the text, then each PNG as an image block.
pub fn prompt_params(session: &str, text: &str, images: &[Vec<u8>]) -> Value {
    let mut blocks = vec![json!({"type": "text", "text": text})];
    blocks.extend(images.iter().map(|png| json!({"type": "image", "mimeType": "image/png", "data": base64(png)})));
    json!({"sessionId": session, "prompt": blocks})
}

pub fn cancel_params(session: &str) -> Value {
    json!({"sessionId": session})
}

/// The answer to `session/request_permission`: the chosen option, or `None` for cancelled.
pub fn permission_outcome(option: Option<&str>) -> Value {
    match option {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

/// Base64 (RFC 4648, padded), from SolidCraft.
pub fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut value = 0_u32;
        for i in 0..3 {
            value = (value << 8) | u32::from(chunk.get(i).copied().unwrap_or(0));
        }
        for i in 0..4_usize {
            if i <= chunk.len() {
                let index = ((value >> (18 - 6 * i)) & 0x3f) as usize;
                out.push(TABLE.get(index).map_or('=', |&byte| char::from(byte)));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What the agent said, or `Other` for a line that is none of these.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    Response { id: u64, result: Result<Value, craft_jsonrpc::RpcError> },
    Request { id: Value, request: AgentRequest },
    Notification(Notification),
    Other,
}

#[derive(Debug, PartialEq)]
pub enum AgentRequest {
    Permission(PermissionRequest),
    /// Anything else, file and terminal requests among them: always refused.
    Other {
        method: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum Notification {
    Update { session: String, update: SessionUpdate },
    Other { method: String },
}

impl Incoming {
    pub fn parse(mut value: Value) -> Self {
        let Some(object) = value.as_object_mut() else { return Self::Other };
        let id = object.remove("id").filter(|id| id.is_number() || id.as_str().is_some_and(|id| id.len() <= MAX_ID_BYTES));
        let params = object.remove("params").unwrap_or(Value::Null);
        if let Some(method) = object.get("method").and_then(Value::as_str).map(str::to_string) {
            return match id {
                Some(id) => Self::Request { id, request: AgentRequest::parse(method, &params) },
                None => Self::Notification(Notification::parse(method, &params)),
            };
        }
        // An answer to one of the client's own requests, which all have whole numbers as ids.
        let Some(id) = id.and_then(|id| id.as_u64()) else { return Self::Other };
        if let Some(error) = object.get("error") {
            return Self::Response { id, result: Err(rpc_error(error)) };
        }
        match object.remove("result") {
            Some(result) => Self::Response { id, result: Ok(result) },
            None => Self::Other,
        }
    }
}

fn rpc_error(error: &Value) -> craft_jsonrpc::RpcError {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = text_at(error, "message", MAX_TITLE_CHARS).unwrap_or_default();
    craft_jsonrpc::RpcError::new(code, message)
}

/// Whether an error says that the user has to sign in.
pub fn is_auth_required(error: &craft_jsonrpc::RpcError) -> bool {
    let message = error.message.to_ascii_lowercase();
    error.code == AUTH_REQUIRED || message.contains("authentication required") || message.contains("auth required")
}

impl AgentRequest {
    fn parse(method: String, params: &Value) -> Self {
        if method == "session/request_permission"
            && let Some(permission) = PermissionRequest::parse(params)
        {
            return Self::Permission(permission);
        }
        Self::Other { method }
    }
}

impl Notification {
    fn parse(method: String, params: &Value) -> Self {
        if method == "session/update"
            && let Some(session) = id_at(params, "sessionId")
            && let Some(update) = params.get("update")
        {
            return Self::Update { session, update: SessionUpdate::parse(update) };
        }
        Self::Other { method }
    }
}

#[derive(Debug, PartialEq)]
pub enum SessionUpdate {
    MessageChunk(ContentBlock),
    ThoughtChunk(ContentBlock),
    ToolCall(ToolCall),
    ToolCallUpdate(ToolCall),
    Plan(Vec<PlanEntry>),
    ConfigOptions(Vec<ConfigOption>),
    Other(String),
}

impl SessionUpdate {
    fn parse(update: &Value) -> Self {
        let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
        let parsed = match kind {
            "agent_message_chunk" => update.get("content").map(|content| Self::MessageChunk(ContentBlock::parse(content))),
            "agent_thought_chunk" => update.get("content").map(|content| Self::ThoughtChunk(ContentBlock::parse(content))),
            "tool_call" => ToolCall::parse(update).map(Self::ToolCall),
            "tool_call_update" => ToolCall::parse(update).map(Self::ToolCallUpdate),
            "plan" => Some(Self::Plan(list(update, "entries", MAX_PLAN_ENTRIES).map(PlanEntry::parse).collect())),
            "config_option_update" => Some(Self::ConfigOptions(config_options(update))),
            _ => None,
        };
        parsed.unwrap_or_else(|| Self::Other(clipped(kind, MAX_TITLE_CHARS)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentBlock {
    Text(String),
    Image { mime: String },
    Audio { mime: String },
    ResourceLink { uri: String },
    Resource { uri: String },
    Other(String),
}

impl ContentBlock {
    fn parse(block: &Value) -> Self {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        let field = |key| text_at(block, key, MAX_TITLE_CHARS).unwrap_or_default();
        match kind {
            "text" => Self::Text(text_at(block, "text", MAX_TEXT_CHARS).unwrap_or_default()),
            "image" => Self::Image { mime: field("mimeType") },
            "audio" => Self::Audio { mime: field("mimeType") },
            "resource_link" => Self::ResourceLink { uri: field("uri") },
            "resource" => Self::Resource { uri: block.get("resource").and_then(|r| text_at(r, "uri", MAX_TITLE_CHARS)).unwrap_or_default() },
            _ => Self::Other(clipped(kind, MAX_TITLE_CHARS)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

impl ToolKind {
    fn parse(name: &str) -> Self {
        match name {
            "read" => Self::Read,
            "edit" => Self::Edit,
            "delete" => Self::Delete,
            "move" => Self::Move,
            "search" => Self::Search,
            "execute" => Self::Execute,
            "think" => Self::Think,
            "fetch" => Self::Fetch,
            "switch_mode" => Self::SwitchMode,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Other,
}

impl ToolStatus {
    fn parse(name: &str) -> Self {
        match name {
            "pending" => Self::Pending,
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => Self::Other,
        }
    }
}

/// A tool call or an update of one: only what the message holds is set.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub title: Option<String>,
    pub name: Option<String>,
    pub kind: Option<ToolKind>,
    pub status: Option<ToolStatus>,
    pub raw_input: Option<Value>,
    pub output: Option<String>,
}

impl ToolCall {
    fn parse(call: &Value) -> Option<Self> {
        let word = |key| call.get(key).and_then(Value::as_str);
        Some(Self {
            id: id_at(call, "toolCallId")?,
            title: text_at(call, "title", MAX_TITLE_CHARS),
            name: text_at(call, "name", MAX_TITLE_CHARS),
            kind: word("kind").map(ToolKind::parse),
            status: word("status").map(ToolStatus::parse),
            raw_input: call.get("rawInput").filter(|input| input.is_object()).cloned(),
            output: output_text(call),
        })
    }
}

/// The call's content as one short text.
fn output_text(call: &Value) -> Option<String> {
    call.get("content")?.as_array()?;
    let parts: Vec<String> = list(call, "content", MAX_CONTENT)
        .filter_map(|item| match item.get("type").and_then(Value::as_str)? {
            "content" => match ContentBlock::parse(item.get("content")?) {
                ContentBlock::Text(text) => Some(text),
                _ => None,
            },
            "diff" => Some(format!("[diff {}]", text_at(item, "path", MAX_TITLE_CHARS).unwrap_or_default())),
            "terminal" => Some("[terminal]".to_string()),
            _ => None,
        })
        .collect();
    Some(clipped(&parts.join("\n"), MAX_OUTPUT_CHARS))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanPriority {
    High,
    Medium,
    Low,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanEntry {
    pub content: String,
    pub priority: PlanPriority,
    pub status: PlanStatus,
}

impl PlanEntry {
    fn parse(entry: &Value) -> Self {
        let word = |key| entry.get(key).and_then(Value::as_str).unwrap_or("");
        Self {
            content: text_at(entry, "content", MAX_TITLE_CHARS).unwrap_or_default(),
            priority: match word("priority") {
                "high" => PlanPriority::High,
                "medium" => PlanPriority::Medium,
                "low" => PlanPriority::Low,
                _ => PlanPriority::Other,
            },
            status: match word("status") {
                "pending" => PlanStatus::Pending,
                "in_progress" => PlanStatus::InProgress,
                "completed" => PlanStatus::Completed,
                _ => PlanStatus::Other,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    pub kind: PermissionKind,
}

impl PermissionOption {
    fn parse(option: &Value) -> Option<Self> {
        let kind = match option.get("kind").and_then(Value::as_str).unwrap_or("") {
            "allow_once" => PermissionKind::AllowOnce,
            "allow_always" => PermissionKind::AllowAlways,
            "reject_once" => PermissionKind::RejectOnce,
            "reject_always" => PermissionKind::RejectAlways,
            _ => PermissionKind::Other,
        };
        Some(Self { id: id_at(option, "optionId")?, name: text_at(option, "name", MAX_TITLE_CHARS).unwrap_or_default(), kind })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PermissionRequest {
    pub session: String,
    pub call: ToolCall,
    pub options: Vec<PermissionOption>,
}

impl PermissionRequest {
    fn parse(params: &Value) -> Option<Self> {
        Some(Self {
            session: id_at(params, "sessionId")?,
            call: ToolCall::parse(params.get("toolCall")?)?,
            options: list(params, "options", MAX_OPTIONS).filter_map(PermissionOption::parse).collect(),
        })
    }
}

/// Why a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Other(String),
}

impl StopReason {
    pub fn parse(result: &Value) -> Self {
        match result.get("stopReason").and_then(Value::as_str).unwrap_or("") {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            "cancelled" => Self::Cancelled,
            other => Self::Other(clipped(other, MAX_TITLE_CHARS)),
        }
    }
}

/// The agent's answer to `initialize`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InitializeReply {
    pub protocol: Option<u64>,
    pub name: String,
    pub version: String,
    pub images: bool,
    pub system_prompt: bool,
    pub antigravity_prompt: bool,
    pub auth_methods: Vec<AuthMethod>,
}

impl InitializeReply {
    pub fn parse(result: &Value) -> Self {
        let info = result.get("agentInfo");
        let field = |key| info.and_then(|info| text_at(info, key, MAX_TITLE_CHARS));
        let at = |path| result.pointer(path);
        Self {
            protocol: result.get("protocolVersion").and_then(Value::as_u64),
            name: field("title").or_else(|| field("name")).unwrap_or_default(),
            version: field("version").unwrap_or_default(),
            images: at("/agentCapabilities/promptCapabilities/image").and_then(Value::as_bool).unwrap_or(false),
            system_prompt: at("/agentCapabilities/sessionCapabilities/systemPrompt").is_some_and(|offer| !offer.is_null()),
            antigravity_prompt: at("/agentCapabilities/_meta/antigravity/systemPrompt/append").and_then(Value::as_bool).unwrap_or(false),
            auth_methods: list(result, "authMethods", MAX_AUTH_METHODS).filter_map(AuthMethod::parse).collect(),
        }
    }
}

/// One way the agent offers to sign in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthMethod {
    pub id: String,
    pub name: String,
    pub description: String,
    pub kind: AuthKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthKind {
    /// The agent signs in itself (it may open a browser): [`crate::Client::authenticate`].
    Agent,
    /// The user runs a command in their own terminal. `command` is the program and arguments some
    /// agents name; otherwise it is the agent's program with `args` added.
    Terminal {
        args: Vec<String>,
        env: Vec<(String, String)>,
        command: Option<(String, Vec<String>)>,
    },
    /// The user sets these environment variables.
    EnvVar {
        vars: Vec<String>,
    },
    Other(String),
}

impl AuthMethod {
    fn parse(method: &Value) -> Option<Self> {
        let id = id_at(method, "id")?;
        let kind = AuthKind::parse(method, &id);
        Some(Self {
            name: text_at(method, "name", MAX_TITLE_CHARS).unwrap_or_else(|| id.clone()),
            description: text_at(method, "description", MAX_TITLE_CHARS).unwrap_or_default(),
            id,
            kind,
        })
    }
}

impl AuthKind {
    fn parse(method: &Value, id: &str) -> Self {
        // An older shape: the command to run stands in `_meta`.
        let meta = method
            .pointer("/_meta/terminal-auth")
            .map(|terminal| (text_at(terminal, "command", MAX_TITLE_CHARS).unwrap_or_default(), strings(terminal, "args")));
        match method.get("type").and_then(Value::as_str).unwrap_or("") {
            "terminal" => {
                Self::Terminal { args: strings(method, "args"), env: pairs(method), command: meta.filter(|(command, _)| !command.is_empty()) }
            }
            "env_var" => Self::EnvVar { vars: list(method, "vars", MAX_OPTIONS).filter_map(|var| text_at(var, "name", MAX_TITLE_CHARS)).collect() },
            "" | "agent" if method.pointer("/_meta/api-key").is_some() => {
                Self::EnvVar { vars: vec![format!("{}_API_KEY", id.split(['-', '_']).next().unwrap_or(id).to_ascii_uppercase())] }
            }
            "" | "agent" => Self::Agent,
            other => Self::Other(clipped(other, MAX_TITLE_CHARS)),
        }
    }
}

/// The `env` object of a terminal sign-in method.
fn pairs(method: &Value) -> Vec<(String, String)> {
    let Some(env) = method.get("env").and_then(Value::as_object) else { return Vec::new() };
    env.iter()
        .take(MAX_OPTIONS)
        .filter_map(|(name, value)| Some((clipped(name, MAX_TITLE_CHARS), clipped(value.as_str()?, MAX_TITLE_CHARS))))
        .collect()
}

/// A setting of the session with a list of values to choose from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    pub category: String,
    pub current: String,
    pub values: Vec<Model>,
}

/// One value to choose, such as a model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub description: String,
}

impl Model {
    fn parse(value: &Value, id_key: &str) -> Option<Self> {
        let id = id_at(value, id_key)?;
        Some(Self {
            name: text_at(value, "name", MAX_TITLE_CHARS).unwrap_or_else(|| id.clone()),
            description: text_at(value, "description", MAX_TITLE_CHARS).unwrap_or_default(),
            id,
        })
    }
}

/// The `select` options of `configOptions`; other kinds are not used.
fn config_options(value: &Value) -> Vec<ConfigOption> {
    list(value, "configOptions", MAX_CONFIG_OPTIONS)
        .filter(|option| option.get("type").and_then(Value::as_str) == Some("select"))
        .filter_map(|option| {
            let id = id_at(option, "id")?;
            Some(ConfigOption {
                name: text_at(option, "name", MAX_TITLE_CHARS).unwrap_or_else(|| id.clone()),
                category: text_at(option, "category", MAX_TITLE_CHARS).unwrap_or_default(),
                current: id_at(option, "currentValue").unwrap_or_default(),
                values: values_of(option),
                id,
            })
        })
        .collect()
}

/// The values of a `select` option, which may stand in groups.
fn values_of(option: &Value) -> Vec<Model> {
    let mut values: Vec<Model> = Vec::new();
    for entry in list(option, "options", MAX_VALUES) {
        let group: Vec<&Value> = match entry.get("options") {
            Some(_) => list(entry, "options", MAX_VALUES).collect(),
            None => vec![entry],
        };
        for value in group {
            if let Some(model) = Model::parse(value, "value")
                && values.len() < MAX_VALUES
                && !values.iter().any(|known| known.id == model.id)
            {
                values.push(model);
            }
        }
    }
    values
}

/// Where a model is chosen: the session's config option, or the older `session/set_model`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelSource {
    Config(String),
    SetModel,
}

/// The models the agent offers and the one in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    pub current: String,
    pub models: Vec<Model>,
    pub source: ModelSource,
}

impl ModelChoice {
    /// From the config option of category `model`.
    pub fn of_config(options: &[ConfigOption]) -> Option<Self> {
        let option = options.iter().find(|option| option.category == "model").or_else(|| options.iter().find(|option| option.id == "model"))?;
        Some(Self { current: option.current.clone(), models: option.values.clone(), source: ModelSource::Config(option.id.clone()) })
    }

    /// From a `session/new` or `session/set_config_option` answer. The config option goes before
    /// the older `models` field, which is not in the published schema.
    pub fn parse(result: &Value) -> Option<Self> {
        if let Some(choice) = Self::of_config(&config_options(result)) {
            return Some(choice);
        }
        let models = result.get("models")?;
        let available: Vec<Model> = list(models, "availableModels", MAX_VALUES).filter_map(|model| Model::parse(model, "modelId")).collect();
        (!available.is_empty()).then(|| Self {
            current: id_at(models, "currentModelId").unwrap_or_default(),
            models: available,
            source: ModelSource::SetModel,
        })
    }
}

/// How long the agent can think before it answers: the levels it names for the model in use, in
/// its order, and the one in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelChoice {
    pub current: String,
    pub levels: Vec<Model>,
    /// The id of the config option that sets it.
    pub option: String,
}

impl LevelChoice {
    /// From the config option of category `thought_level`. `None` when the agent names no level,
    /// as with a model that has none.
    pub fn of_config(options: &[ConfigOption]) -> Option<Self> {
        let option = options.iter().find(|option| option.category == "thought_level" && !option.values.is_empty())?;
        Some(Self { current: option.current.clone(), levels: option.values.clone(), option: option.id.clone() })
    }

    /// From a `session/new` or `session/set_config_option` answer. The outer `None` says that the
    /// answer has no config options at all, so that what was known before still stands.
    pub fn parse(result: &Value) -> Option<Option<Self>> {
        result.get("configOptions")?.as_array()?;
        Some(Self::of_config(&config_options(result)))
    }
}

/// The session's id in a `session/new` answer.
pub fn session_id(result: &Value) -> Option<String> {
    id_at(result, "sessionId")
}

/// An id: a string that is not empty and not over 1024 bytes. Never cut, since it is sent back.
fn id_at(value: &Value, key: &str) -> Option<String> {
    let id = value.get(key)?.as_str()?;
    (!id.is_empty() && id.len() <= MAX_ID_BYTES).then(|| id.to_string())
}

fn text_at(value: &Value, key: &str, max: usize) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(|text| clipped(text, max))
}

/// The first `max` characters.
fn clipped(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The first `max` items of the array at `key`; nothing when it is no array.
fn list<'a>(value: &'a Value, key: &str, max: usize) -> impl Iterator<Item = &'a Value> {
    value.get(key).and_then(Value::as_array).into_iter().flatten().take(max)
}

fn strings(value: &Value, key: &str) -> Vec<String> {
    list(value, key, MAX_OPTIONS).filter_map(Value::as_str).map(|text| clipped(text, MAX_TITLE_CHARS)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(body: Value) -> SessionUpdate {
        match Incoming::parse(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": body}})) {
            Incoming::Notification(Notification::Update { update, .. }) => update,
            other => SessionUpdate::Other(format!("{other:?}")),
        }
    }

    #[test]
    fn base64_matches_the_rfc_examples() {
        let cases = [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")];
        for (text, encoded) in cases {
            assert_eq!(base64(text.as_bytes()), encoded);
        }
    }

    #[test]
    fn a_session_closes_the_built_in_tools_and_puts_the_note_where_it_is_taken() {
        let servers = [McpServer { name: "app".into(), command: "app-cli".into(), args: vec!["mcp".into()], env: vec![("A".into(), "1".into())] }];
        let plain = session_new_params(Path::new("work"), &servers, "note", None, &InitializeReply::default());
        assert_eq!(plain["mcpServers"][0], json!({"name": "app", "command": "app-cli", "args": ["mcp"], "env": [{"name": "A", "value": "1"}]}));
        assert_eq!(plain["_meta"]["systemPrompt"], json!({"append": "note"}));
        assert_eq!(plain["_meta"]["claudeCode"]["options"]["tools"], json!(["ExitPlanMode"]));
        assert_eq!(plain["_meta"]["claudeCode"]["options"]["allowDangerouslySkipPermissions"], json!(false));
        assert_eq!(plain["_meta"]["claudeCode"]["options"]["strictMcpConfig"], json!(true));
        assert_eq!(plain["_meta"]["claudeCode"]["options"]["persistSession"], json!(false));
        assert_eq!(plain["_meta"]["claudeCode"]["options"]["settings"], json!({"disableAllHooks": true}));
        let closed = plain["_meta"]["claudeCode"]["options"]["disallowedTools"].as_array().map_or(0, Vec::len);
        assert_eq!(closed, 13);
        assert!(plain.get("systemPrompt").is_none() && plain["_meta"].get("antigravity").is_none());

        let offers = InitializeReply { system_prompt: true, antigravity_prompt: true, ..InitializeReply::default() };
        let offered = session_new_params(Path::new("work"), &servers, "note", None, &offers);
        assert_eq!(offered["systemPrompt"], json!({"mode": "append", "content": [{"type": "text", "text": "note"}]}));
        assert_eq!(offered["_meta"]["antigravity"], json!({"systemPrompt": {"append": "note"}}));

        let silent = session_new_params(Path::new("work"), &servers, "", None, &offers);
        assert!(silent.get("systemPrompt").is_none() && silent["_meta"].get("systemPrompt").is_none());
    }

    #[test]
    fn a_readable_folder_opens_read_for_that_folder_alone() {
        let agent = InitializeReply::default();
        let folder = Path::new("C:\\work\\files");
        let params = session_new_params(Path::new("work"), &[], "", Some(folder), &agent);
        let options = &params["_meta"]["claudeCode"]["options"];
        assert_eq!(options["tools"], json!(["ExitPlanMode", "Read"]));
        assert_eq!(options["allowedTools"], json!(["Read(//c/work/files/**)"]));
        let closed = options["disallowedTools"].as_array().map_or(0, Vec::len);
        assert_eq!(closed, 12);
        assert!(!options["disallowedTools"].as_array().is_some_and(|tools| tools.contains(&json!("Read"))));
        assert_eq!(read_rule(Path::new("/tmp/work/files/")), "Read(//tmp/work/files/**)");

        // Without one nothing changes: no tool is opened and nothing is allowed beforehand.
        let params = session_new_params(Path::new("work"), &[], "", None, &agent);
        let options = &params["_meta"]["claudeCode"]["options"];
        assert_eq!(options["tools"], json!(["ExitPlanMode"]));
        assert!(options.get("allowedTools").is_none());
    }

    #[test]
    fn unknown_kinds_are_kept_and_unknown_fields_ignored() {
        assert_eq!(update(json!({"sessionUpdate": "usage_update", "used": 1})), SessionUpdate::Other("usage_update".into()));
        let chunk = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "video", "data": "x"}, "new": 1});
        assert_eq!(update(chunk), SessionUpdate::MessageChunk(ContentBlock::Other("video".into())));
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "t", "kind": "paint", "status": "waiting"});
        let SessionUpdate::ToolCall(call) = update(call) else { panic!("not a tool call") };
        assert_eq!((call.kind, call.status, call.output), (Some(ToolKind::Other), Some(ToolStatus::Other), None));
        // An update that lacks what makes it usable is kept by name only.
        assert_eq!(update(json!({"sessionUpdate": "tool_call"})), SessionUpdate::Other("tool_call".into()));
    }

    #[test]
    fn hostile_values_are_bounded() {
        let entries: Vec<Value> = (0..500).map(|_| json!({"content": "x".repeat(2000)})).collect();
        let SessionUpdate::Plan(plan) = update(json!({"sessionUpdate": "plan", "entries": entries})) else { panic!("no plan") };
        assert_eq!(plan.len(), MAX_PLAN_ENTRIES);
        assert!(plan.iter().all(|entry| entry.content.len() == MAX_TITLE_CHARS));
        let long = "i".repeat(MAX_ID_BYTES + 1);
        assert_eq!(session_id(&json!({"sessionId": long})), None);
        for junk in [json!(1), json!([]), json!({"id": {}}), json!({"id": "x", "result": 1}), json!({"id": 1})] {
            assert_eq!(Incoming::parse(junk), Incoming::Other);
        }
    }

    #[test]
    fn a_file_request_is_no_permission_and_is_refused() {
        let asked = Incoming::parse(json!({"jsonrpc": "2.0", "id": 7, "method": "fs/read_text_file", "params": {"path": "x"}}));
        assert_eq!(asked, Incoming::Request { id: json!(7), request: AgentRequest::Other { method: "fs/read_text_file".into() } });
        let answer = not_served(&json!(7), "fs/read_text_file");
        assert_eq!(answer["error"]["code"], json!(METHOD_NOT_FOUND));
        assert_eq!(answer["id"], json!(7));
    }

    #[test]
    fn sign_in_methods_are_told_apart() {
        let reply = InitializeReply::parse(&json!({"protocolVersion": 1, "authMethods": [
            {"id": "login", "name": "Log in"},
            {"id": "term", "type": "terminal", "args": ["login"], "env": {"A": "1"}},
            {"id": "old", "type": "terminal", "_meta": {"terminal-auth": {"command": "node", "args": ["cli.js"]}}},
            {"id": "openai-api-key", "_meta": {"api-key": {}}},
            {"id": "vars", "type": "env_var", "vars": [{"name": "KEY"}]},
            {"name": "no id"},
        ]}));
        let kinds: Vec<&AuthKind> = reply.auth_methods.iter().map(|method| &method.kind).collect();
        assert_eq!(
            kinds,
            vec![
                &AuthKind::Agent,
                &AuthKind::Terminal { args: vec!["login".into()], env: vec![("A".into(), "1".into())], command: None },
                &AuthKind::Terminal { args: vec![], env: vec![], command: Some(("node".into(), vec!["cli.js".into()])) },
                &AuthKind::EnvVar { vars: vec!["OPENAI_API_KEY".into()] },
                &AuthKind::EnvVar { vars: vec!["KEY".into()] },
            ]
        );
    }

    #[test]
    fn models_come_from_the_config_option_before_the_older_field() {
        let both = json!({
            "configOptions": [{"id": "m", "category": "model", "type": "select", "currentValue": "b", "options": [
                {"group": "g", "name": "G", "options": [{"value": "a", "name": "A"}, {"value": "b", "name": "B"}]},
                {"value": "a", "name": "again"},
            ]}],
            "models": {"currentModelId": "z", "availableModels": [{"modelId": "z"}]},
        });
        let choice = ModelChoice::parse(&both);
        assert_eq!(choice.as_ref().map(|choice| choice.source.clone()), Some(ModelSource::Config("m".into())));
        assert_eq!(choice.map(|choice| choice.models.iter().map(|model| model.id.clone()).collect::<Vec<_>>()), Some(vec!["a".into(), "b".into()]));
        let older = ModelChoice::parse(&json!({"models": both["models"]}));
        assert_eq!(older.map(|choice| (choice.current, choice.source)), Some(("z".into(), ModelSource::SetModel)));
        assert_eq!(ModelChoice::parse(&json!({})), None);
    }

    /// The shapes of Claude Code (`effort`) and Codex (`reasoning_effort`): the category tells.
    #[test]
    fn levels_come_from_the_option_of_their_category_in_the_agents_order() {
        let of = |options: Value| LevelChoice::parse(&json!({"configOptions": options}));
        let named = of(json!([
            {"id": "model", "category": "model", "type": "select", "currentValue": "a", "options": [{"value": "a"}]},
            {"id": "effort", "category": "thought_level", "type": "select", "currentValue": "high", "options": [
                {"value": "low", "name": "Low"}, {"value": "high", "name": "High", "description": "Thinks longer"},
            ]},
        ]))
        .flatten()
        .unwrap();
        assert_eq!((named.current.as_str(), named.option.as_str()), ("high", "effort"));
        assert_eq!(named.levels.iter().map(|level| level.name.as_str()).collect::<Vec<_>>(), ["Low", "High"]);
        assert_eq!(named.levels[1].description, "Thinks longer");
        // A model without levels, an option without values, and one that is no list of values.
        assert_eq!(of(json!([])), Some(None));
        assert_eq!(of(json!([{"id": "effort", "category": "thought_level", "type": "select", "options": []}])), Some(None));
        assert_eq!(of(json!([{"id": "effort", "category": "thought_level", "type": "boolean", "currentValue": true}])), Some(None));
        // No config options at all says nothing of the levels.
        assert_eq!(LevelChoice::parse(&json!({})), None);
        assert_eq!(of(json!("nonsense")), None);
    }
}
