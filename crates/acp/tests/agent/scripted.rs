//! A scripted agent for this crate's tests: `craft-acp-test-agent <scenario> [folder]`. It speaks
//! just enough of the protocol to play one scenario, and records what the client sent in files in
//! `folder`. It is not part of the library.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

/// No process of a test lives longer than this.
const LIFE: Duration = Duration::from_secs(30);
const BEAT: Duration = Duration::from_millis(20);

fn main() {
    std::thread::spawn(|| {
        std::thread::sleep(LIFE);
        std::process::exit(9);
    });
    let args: Vec<String> = std::env::args().skip(1).collect();
    let scenario = args.first().map(String::as_str).unwrap_or("");
    let folder = args.get(1).map(PathBuf::from);
    match scenario {
        "--version" => version(),
        "beat" => {
            if let Some(file) = folder {
                beat(&file);
            }
        }
        _ => Agent { scenario: scenario.to_string(), folder, signed_in: false, prompt: None }.run(),
    }
}

/// Under the name `codex-acp` the version never comes, for the time limit's test.
fn version() {
    let stalls = std::env::current_exe().is_ok_and(|path| path.file_stem().is_some_and(|stem| stem == "codex-acp"));
    if stalls {
        std::thread::sleep(LIFE);
    }
    send_bytes(b"scripted-agent 1.2.3\n");
}

/// Append to `file` until ended, so that a test can see whether this process still runs.
fn beat(file: &Path) {
    loop {
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
            let _ = file.write_all(b".");
        }
        std::thread::sleep(BEAT);
    }
}

fn send_bytes(bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

fn send(message: &Value) {
    send_bytes(format!("{message}\n").as_bytes());
}

fn reply(id: &Value, result: Value) {
    send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn refuse(id: &Value, code: i64, message: &str) {
    send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
}

fn update(session: &str, body: Value) {
    send(&json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": body}}));
}

fn chunk(text: &str) {
    update("s1", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
}

/// The options with `model` and `level` in use. Model B has no levels.
fn options(model: &str, level: &str) -> Value {
    let models = json!({"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": model,
        "options": [{"value": "a", "name": "Model A"}, {"value": "b", "name": "Model B"}]});
    let levels = json!({"id": "effort", "name": "Effort", "category": "thought_level", "type": "select", "currentValue": level,
        "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]});
    if model == "b" { json!([models]) } else { json!([models, levels]) }
}

fn initialized(scenario: &str) -> Value {
    json!({
        "protocolVersion": if scenario == "version-2" { 2 } else { 1 },
        "agentInfo": {"name": "scripted", "title": "Scripted Agent", "version": "1.2.3"},
        "agentCapabilities": {"promptCapabilities": {"image": true}, "sessionCapabilities": {"systemPrompt": {}}},
        "authMethods": [
            {"id": "login", "name": "Log in"},
            {"id": "term", "name": "Log in in a terminal", "type": "terminal", "args": ["login"]},
        ],
    })
}

struct Agent {
    scenario: String,
    folder: Option<PathBuf>,
    signed_in: bool,
    /// The id of the turn that waits for its end.
    prompt: Option<Value>,
}

impl Agent {
    fn run(mut self) {
        let cwd = std::env::current_dir().unwrap_or_default();
        self.record("env.json", &json!({"path": std::env::var_os("PATH").is_some(), "cwd": cwd.to_string_lossy()}));
        self.begin();
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Ok(message) = serde_json::from_str::<Value>(&line) {
                self.handle(&message);
            }
        }
        // A hung agent does not notice that its input has ended.
        if self.scenario == "hang" {
            std::thread::sleep(LIFE);
        }
    }

    /// What a scenario does before it listens.
    fn begin(&self) {
        match self.scenario.as_str() {
            "hang" => {
                self.start_child();
                if let Some(folder) = &self.folder {
                    let file = folder.join("agent.beat");
                    std::thread::spawn(move || beat(&file));
                }
            }
            "leaves-child" => self.start_child(),
            "garbage" => {
                send_bytes(b"this is not JSON\n");
                send_bytes(b"\xff\xfe\n");
                send_bytes(format!("{}{}\n", "[".repeat(200), "]".repeat(200)).as_bytes());
            }
            "long-line" => {
                let mut line = vec![b'x'; 9 * 1024 * 1024];
                line.push(b'\n');
                send_bytes(&line);
            }
            "noisy" => {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(&vec![b'x'; 100 * 1024]);
                let _ = err.write_all(b"the end\n");
                let _ = err.flush();
                std::process::exit(1);
            }
            _ => {}
        }
    }

    /// A child of the agent's own that beats in `child.beat`.
    fn start_child(&self) {
        let (Some(folder), Ok(exe)) = (&self.folder, std::env::current_exe()) else { return };
        let mut command = Command::new(exe);
        command.arg("beat").arg(folder.join("child.beat")).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Ok(mut child) = command.spawn() {
            std::thread::spawn(move || child.wait());
        }
    }

    fn record(&self, name: &str, value: &Value) {
        if let Some(folder) = &self.folder {
            let _ = std::fs::write(folder.join(name), value.to_string());
        }
    }

    fn handle(&mut self, message: &Value) {
        let id = message.get("id").cloned().unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or_default();
        match message.get("method").and_then(Value::as_str) {
            Some("initialize") if self.scenario != "deaf" => {
                self.record("initialize.json", &params);
                reply(&id, initialized(&self.scenario));
            }
            Some("authenticate") => {
                self.signed_in = true;
                reply(&id, json!({}));
            }
            Some("session/new") => self.new_session(&id, &params),
            Some("session/prompt") => self.take_prompt(id, &params),
            Some("session/cancel") if self.scenario == "cancel" => self.finish("cancelled"),
            Some("session/set_config_option") => {
                let value = params.get("value").and_then(Value::as_str).unwrap_or("");
                let answer = if params.get("configId") == Some(&json!("effort")) {
                    self.record("level.json", &params);
                    options("a", value)
                } else {
                    self.record("model.json", &params);
                    options(value, "low")
                };
                reply(&id, json!({"configOptions": answer}));
            }
            Some(_) => {}
            None => self.answered(&id, message),
        }
    }

    fn new_session(&mut self, id: &Value, params: &Value) {
        self.record("session.json", params);
        if self.scenario == "signin" && !self.signed_in {
            refuse(id, -32000, "Authentication required");
        } else {
            reply(id, json!({"sessionId": "s1", "configOptions": options("a", "low")}));
        }
    }

    fn take_prompt(&mut self, id: Value, params: &Value) {
        self.record("prompt.json", params);
        self.prompt = Some(id.clone());
        match self.scenario.as_str() {
            "permission" => ask_permission(),
            "crash" => {
                chunk("half");
                let _ = writeln!(std::io::stderr(), "oh no");
                std::process::exit(3);
            }
            "hang" | "cancel" => chunk("working"),
            "signin-prompt" => refuse(&id, -32000, "Authentication required"),
            "fails" => refuse(&id, -32603, "boom"),
            "mute" => {}
            _ => play_turn(),
        }
    }

    /// The client's answers to the agent's own requests end the turn.
    fn answered(&mut self, id: &Value, message: &Value) {
        if id == &json!("fs-1") {
            self.record("fs.json", message);
            self.finish("end_turn");
        } else if id == &json!(100) {
            let outcome = message.pointer("/result/outcome").cloned().unwrap_or_default();
            self.record("permission.json", &outcome);
            let cancelled = outcome.get("outcome").and_then(Value::as_str) == Some("cancelled");
            self.finish(if cancelled { "cancelled" } else { "end_turn" });
        }
    }

    fn finish(&mut self, reason: &str) {
        if let Some(id) = self.prompt.take() {
            reply(&id, json!({"stopReason": reason}));
        }
    }
}

fn ask_permission() {
    send(&json!({"jsonrpc": "2.0", "id": 100, "method": "session/request_permission", "params": {
        "sessionId": "s1",
        "toolCall": {"toolCallId": "t2", "title": "Delete a wire"},
        "options": [
            {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
            {"optionId": "no", "name": "Reject", "kind": "reject_once"},
        ],
    }}));
}

/// One of everything, then a file request whose answer ends the turn.
fn play_turn() {
    update("s1", json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}}));
    chunk("Hel");
    update("other", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "not ours"}}));
    chunk("lo");
    update(
        "s1",
        json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Add a wire", "kind": "edit", "status": "pending",
        "rawInput": {"from": "X1"}}),
    );
    update(
        "s1",
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
        "content": [{"type": "content", "content": {"type": "text", "text": "done"}}]}),
    );
    update("s1", json!({"sessionUpdate": "plan", "entries": [{"content": "one", "priority": "high", "status": "completed"}]}));
    update("s1", json!({"sessionUpdate": "usage_update", "used": 1}));
    send(&json!({"jsonrpc": "2.0", "id": "fs-1", "method": "fs/read_text_file", "params": {"sessionId": "s1", "path": "x"}}));
}
