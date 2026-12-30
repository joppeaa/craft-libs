//! The client against the scripted agent of `tests/agent/scripted.rs`: each state, each failure and
//! the end of the process tree. No real agent is started.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use craft_acp::lines::LineFault;
use craft_acp::message::{AuthKind, ClientInfo, ContentBlock, McpServer, PlanEntry, PlanPriority, PlanStatus, StopReason, ToolStatus};
use craft_acp::{AgentInfo, Cause, Client, Event, Limits, Options, Program, Refused, State, TurnEnd};
use serde_json::{Value, json};

const AGENT: &str = env!("CARGO_BIN_EXE_craft-acp-test-agent");

/// A new, empty folder of this test.
fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(std::fs::create_dir_all(&dir).is_ok());
    dir
}

fn options(dir: &Path) -> Options {
    let info = ClientInfo { name: "test".into(), title: "Test".into(), version: "0".into() };
    let mut options = Options::new(info, dir);
    let long = Duration::from_secs(5);
    options.limits = Limits {
        start: long,
        answer: long,
        sign_in: long,
        silence: long,
        cancel: Duration::from_secs(1),
        grace: Duration::from_millis(200),
        end: Duration::from_secs(3),
    };
    options.system_note = "note".into();
    options.mcp_servers = vec![McpServer { name: "app".into(), command: dir.join("app"), args: vec!["mcp".into()], env: vec![] }];
    options
}

fn program(scenario: &str, dir: &Path) -> Program {
    Program::new(AGENT, [scenario.to_string(), dir.to_string_lossy().into_owned()])
}

fn start(scenario: &str, dir: &Path) -> Client {
    Client::start(program(scenario, dir), options(dir))
}

/// Poll until an event is what `wanted` says; everything seen up to then.
fn until(client: &mut Client, wanted: impl Fn(&Event) -> bool) -> Vec<Event> {
    let start = Instant::now();
    let mut seen = Vec::new();
    while start.elapsed() < Duration::from_secs(10) {
        let events = client.poll();
        let found = events.iter().any(&wanted);
        seen.extend(events);
        if found {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("not seen; got {seen:?}");
}

fn ready(event: &Event) -> bool {
    *event == Event::State(State::Ready)
}

fn turn_end(event: &Event) -> bool {
    matches!(event, Event::TurnEnded(_))
}

fn failed(event: &Event) -> bool {
    matches!(event, Event::State(State::Failed { .. }))
}

fn started(scenario: &str, dir: &Path) -> Client {
    let mut client = start(scenario, dir);
    until(&mut client, ready);
    client
}

fn cause(client: &Client) -> Option<Cause> {
    match client.state() {
        State::Failed { why } => Some(why.cause.clone()),
        _ => None,
    }
}

fn texts(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Message(ContentBlock::Text(text)) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn read(dir: &Path, name: &str) -> Value {
    std::fs::read_to_string(dir.join(name)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

fn size(file: &Path) -> u64 {
    std::fs::metadata(file).map_or(0, |data| data.len())
}

/// Whether the process that beats in `file` runs: it has written and writes again.
fn beats(file: &Path) -> bool {
    let start = Instant::now();
    let mut first = 0;
    while start.elapsed() < Duration::from_secs(5) {
        let now = size(file);
        if first > 0 && now > first {
            return true;
        }
        if first == 0 {
            first = now;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Whether the process that beats in `file` is gone: nothing more for a while.
fn stops(file: &Path) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        let before = size(file);
        std::thread::sleep(Duration::from_millis(250));
        if size(file) == before {
            return true;
        }
    }
    false
}

/// A hung agent in a turn, with its child, both seen running.
fn hung(dir: &Path) -> Client {
    let mut client = started("hang", dir);
    assert_eq!(client.prompt("go", &[]), Ok(()));
    until(&mut client, |event| matches!(event, Event::Message(_)));
    assert!(beats(&dir.join("agent.beat")) && beats(&dir.join("child.beat")));
    client
}

fn both_stop(dir: &Path) -> bool {
    stops(&dir.join("agent.beat")) && stops(&dir.join("child.beat"))
}

#[test]
fn a_turn_goes_from_the_handshake_to_its_stop_reason() {
    let dir = folder("turn");
    let mut client = start("turn", &dir);
    assert_eq!(*client.state(), State::Starting);
    assert_eq!(client.prompt("too early", &[]), Err(Refused::NotReady));
    until(&mut client, ready);
    assert_eq!(client.agent(), Some(AgentInfo { name: "Scripted Agent".into(), version: "1.2.3".into(), images: true }));
    assert_eq!(client.models().map(|choice| (choice.current.clone(), choice.models.len())), Some(("a".into(), 2)));
    let capabilities = read(&dir, "initialize.json")["clientCapabilities"].clone();
    assert_eq!((&capabilities["fs"]["readTextFile"], &capabilities["terminal"]), (&json!(false), &json!(false)));
    let session = read(&dir, "session.json");
    assert_eq!(session["cwd"], json!(dir.to_string_lossy()));
    assert_eq!(session["mcpServers"][0]["args"], json!(["mcp"]));
    assert_eq!(session["systemPrompt"]["content"][0]["text"], json!("note"));

    assert_eq!(client.prompt("hi", &[vec![1, 2, 3]]), Ok(()));
    assert_eq!(*client.state(), State::Working);
    assert_eq!(client.prompt("again", &[]), Err(Refused::NotReady));
    let events = until(&mut client, turn_end);
    assert_eq!(texts(&events), ["Hel", "lo"]);
    assert!(events.contains(&Event::Thought(ContentBlock::Text("thinking".into()))));
    assert!(events.iter().any(|e| matches!(e, Event::ToolCall(call) if call.id == "t1" && call.raw_input == Some(json!({"from": "X1"})))));
    assert!(
        events.iter().any(
            |e| matches!(e, Event::ToolCallUpdate(call) if call.status == Some(ToolStatus::Completed) && call.output.as_deref() == Some("done"))
        )
    );
    let plan = vec![PlanEntry { content: "one".into(), priority: PlanPriority::High, status: PlanStatus::Completed }];
    assert!(events.contains(&Event::Plan(plan)));
    assert!(events.contains(&Event::TurnEnded(TurnEnd::Stopped(StopReason::EndTurn))));
    assert_eq!(*client.state(), State::Ready);
    assert_eq!(read(&dir, "prompt.json")["prompt"][1], json!({"type": "image", "mimeType": "image/png", "data": "AQID"}));
    assert_eq!(read(&dir, "fs.json")["error"]["code"], json!(-32601));
}

#[test]
fn another_model_is_set_with_the_offered_option() {
    let dir = folder("model");
    let mut client = started("turn", &dir);
    assert_eq!(client.set_model("z"), Err(Refused::UnknownModel));
    assert_eq!(client.set_model("b"), Ok(()));
    until(&mut client, |event| matches!(event, Event::Models(choice) if choice.current == "b"));
    assert_eq!(read(&dir, "model.json"), json!({"sessionId": "s1", "configId": "model", "value": "b"}));
}

#[test]
fn a_level_is_set_with_the_offered_option_and_goes_with_a_model_that_has_none() {
    let dir = folder("level");
    let mut client = started("turn", &dir);
    let current = |client: &Client| client.levels().map(|choice| (choice.current.clone(), choice.levels.len()));
    assert_eq!(current(&client), Some(("low".into(), 2)));
    assert_eq!(client.set_level("endless"), Err(Refused::UnknownLevel));
    assert!(!client.settling());
    assert_eq!(client.set_level("high"), Ok(()));
    assert!(client.settling());
    until(&mut client, |event| matches!(event, Event::Levels(Some(choice)) if choice.current == "high"));
    assert!(!client.settling());
    assert_eq!(read(&dir, "level.json"), json!({"sessionId": "s1", "configId": "effort", "value": "high"}));
    assert_eq!(client.set_model("b"), Ok(()));
    until(&mut client, |event| *event == Event::Levels(None));
    assert_eq!(client.set_level("high"), Err(Refused::UnknownLevel));
    // Back on the first model the agent starts at its own level again.
    assert_eq!(client.set_model("a"), Ok(()));
    until(&mut client, |event| matches!(event, Event::Levels(Some(choice)) if choice.current == "low"));
}

#[test]
fn a_question_gets_one_of_its_answers() {
    let dir = folder("permission");
    let mut client = started("permission", &dir);
    assert_eq!(client.prompt("go", &[]), Ok(()));
    let events = until(&mut client, |event| matches!(event, Event::Permission { .. }));
    let key = events.iter().find_map(|event| match event {
        Event::Permission { key, options, .. } if options.len() == 2 => Some(*key),
        _ => None,
    });
    let key = key.unwrap_or(u64::MAX);
    assert_eq!(client.answer_permission(key, Some("maybe")), Err(Refused::UnknownOption));
    assert_eq!(client.answer_permission(key, Some("yes")), Ok(()));
    assert_eq!(client.answer_permission(key, Some("yes")), Err(Refused::UnknownPermission));
    let events = until(&mut client, turn_end);
    assert!(events.contains(&Event::TurnEnded(TurnEnd::Stopped(StopReason::EndTurn))));
    assert_eq!(read(&dir, "permission.json"), json!({"outcome": "selected", "optionId": "yes"}));
}

#[test]
fn cancel_answers_the_open_question_as_cancelled() {
    let dir = folder("cancel-question");
    let mut client = started("permission", &dir);
    assert_eq!(client.prompt("go", &[]), Ok(()));
    until(&mut client, |event| matches!(event, Event::Permission { .. }));
    client.cancel();
    let events = until(&mut client, turn_end);
    assert!(events.contains(&Event::TurnEnded(TurnEnd::Stopped(StopReason::Cancelled))));
    assert_eq!(read(&dir, "permission.json"), json!({"outcome": "cancelled"}));
}

#[test]
fn a_cancelled_turn_ends_and_the_agent_stays() {
    let dir = folder("cancel");
    let mut client = started("cancel", &dir);
    assert_eq!(client.prompt("go", &[]), Ok(()));
    until(&mut client, |event| matches!(event, Event::Message(_)));
    client.cancel();
    until(&mut client, turn_end);
    // Past the cancel limit it is still there.
    std::thread::sleep(Duration::from_millis(1100));
    client.poll();
    assert_eq!(*client.state(), State::Ready);
}

#[test]
fn a_prompt_the_agent_refuses_ends_the_turn_and_not_the_agent() {
    let dir = folder("fails");
    let mut client = started("fails", &dir);
    assert_eq!(client.prompt("go", &[]), Ok(()));
    let events = until(&mut client, turn_end);
    assert!(events.contains(&Event::TurnEnded(TurnEnd::Error("boom".into()))));
    assert_eq!(*client.state(), State::Ready);
}

#[test]
fn signing_in_in_the_agents_own_way_leads_to_a_session() {
    let dir = folder("signin");
    let mut client = start("signin", &dir);
    until(&mut client, |event| matches!(event, Event::State(State::SignInNeeded { .. })));
    let State::SignInNeeded { methods } = client.state().clone() else { panic!("{:?}", client.state()) };
    assert_eq!(methods.iter().map(|method| method.id.as_str()).collect::<Vec<_>>(), ["login", "term"]);
    assert_eq!(methods.last().map(|method| method.kind.clone()), Some(AuthKind::Terminal { args: vec!["login".into()], env: vec![], command: None }));
    assert_eq!(client.prompt("go", &[]), Err(Refused::NotReady));
    assert_eq!(client.authenticate("nope"), Err(Refused::UnknownMethod));
    assert_eq!(client.authenticate("login"), Ok(()));
    until(&mut client, ready);
}

#[test]
fn a_prompt_that_needs_signing_in_says_so() {
    let dir = folder("signin-prompt");
    let mut client = started("signin-prompt", &dir);
    assert_eq!(client.prompt("go", &[]), Ok(()));
    let events = until(&mut client, turn_end);
    assert!(events.contains(&Event::TurnEnded(TurnEnd::SignInNeeded)));
    assert!(matches!(client.state(), State::SignInNeeded { .. }));
}

#[test]
fn lines_that_cannot_be_read_are_named_and_end_nothing() {
    let dir = folder("garbage");
    let mut client = start("garbage", &dir);
    let events = until(&mut client, ready);
    let bad: Vec<(u64, LineFault)> = events
        .iter()
        .filter_map(|event| match event {
            Event::BadLine { line, fault } => Some((*line, *fault)),
            _ => None,
        })
        .collect();
    assert_eq!(bad, [(1, LineFault::NotJson), (2, LineFault::NotUtf8), (3, LineFault::TooDeep)]);
}

#[test]
fn a_line_too_long_is_skipped() {
    let dir = folder("long-line");
    let mut client = start("long-line", &dir);
    let events = until(&mut client, ready);
    assert!(events.contains(&Event::BadLine { line: 1, fault: LineFault::TooLong }));
}

#[test]
fn an_agent_that_crashes_in_a_turn_is_reported_with_its_last_words() {
    let dir = folder("crash");
    let mut client = started("crash", &dir);
    assert_eq!(client.prompt("go", &[]), Ok(()));
    let events = until(&mut client, failed);
    assert_eq!(texts(&events), ["half"]);
    assert_eq!(cause(&client), Some(Cause::Exited(Some(3))));
    let State::Failed { why } = client.state() else { panic!("not failed") };
    assert!(why.stderr.contains("oh no"), "{}", why.stderr);
    assert_eq!(client.prompt("go", &[]), Err(Refused::NotReady));
}

#[test]
fn only_the_end_of_standard_error_is_kept() {
    let dir = folder("noisy");
    let mut client = start("noisy", &dir);
    until(&mut client, failed);
    assert_eq!(cause(&client), Some(Cause::Exited(Some(1))));
    let State::Failed { why } = client.state() else { panic!("not failed") };
    assert!(why.stderr.len() <= 64 * 1024 && why.stderr.ends_with("the end"), "{}", why.stderr.len());
}

#[test]
fn a_handshake_without_an_answer_ends_at_its_limit() {
    let dir = folder("deaf");
    let mut options = options(&dir);
    options.limits.start = Duration::from_millis(300);
    let mut client = Client::start(program("deaf", &dir), options);
    until(&mut client, failed);
    assert_eq!(cause(&client), Some(Cause::NoAnswer("initialize")));
}

#[test]
fn a_silent_turn_ends_at_its_limit() {
    let dir = folder("mute");
    let mut options = options(&dir);
    options.limits.silence = Duration::from_millis(300);
    let mut client = Client::start(program("mute", &dir), options);
    until(&mut client, ready);
    assert_eq!(client.prompt("go", &[]), Ok(()));
    until(&mut client, failed);
    assert_eq!(cause(&client), Some(Cause::NoAnswer("session/prompt")));
}

#[test]
fn another_protocol_version_is_refused() {
    let dir = folder("version-2");
    let mut client = start("version-2", &dir);
    until(&mut client, failed);
    assert!(matches!(cause(&client), Some(Cause::Protocol(why)) if why.contains("version 2")));
}

#[test]
fn a_program_that_is_not_there_fails_at_once() {
    let dir = folder("missing");
    let mut client = Client::start(Program::new("craft-acp-no-such-agent", Vec::<String>::new()), options(&dir));
    assert!(matches!(cause(&client), Some(Cause::Start(_))));
    assert!(client.poll().iter().any(failed));
    let no_folder = Client::start(program("turn", &dir), options(Path::new("relative")));
    assert!(matches!(cause(&no_folder), Some(Cause::Start(_))));
}

#[test]
fn a_hung_agent_that_is_cancelled_is_ended_with_its_child() {
    let dir = folder("hang-cancel");
    let mut client = hung(&dir);
    client.cancel();
    until(&mut client, failed);
    assert_eq!(cause(&client), Some(Cause::NoAnswer("session/cancel")));
    assert!(both_stop(&dir));
}

#[test]
fn close_ends_the_whole_tree() {
    let dir = folder("hang-close");
    let mut client = hung(&dir);
    client.close();
    assert_eq!(*client.state(), State::Closed);
    assert!(client.poll().contains(&Event::State(State::Closed)));
    assert_eq!(client.prompt("go", &[]), Err(Refused::NotReady));
    assert!(both_stop(&dir));
}

#[test]
fn dropping_the_client_ends_the_whole_tree_within_the_limit() {
    let dir = folder("hang-drop");
    let client = hung(&dir);
    let start = Instant::now();
    drop(client);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(both_stop(&dir));
}

/// Where the agent ends by itself once its input closes, its group still holds what it started.
/// Windows has no such group; see the README.
#[cfg(unix)]
#[test]
fn a_child_left_by_an_agent_that_ended_is_ended_too() {
    let dir = folder("leaves-child");
    let mut client = started("leaves-child", &dir);
    assert!(beats(&dir.join("child.beat")));
    client.close();
    assert!(stops(&dir.join("child.beat")));
}

#[test]
fn an_npm_shim_starts_its_target_without_a_shell_and_without_removed_variables() {
    let dir = folder("shim");
    let target = dir.join("agent.exe");
    assert!(std::fs::hard_link(AGENT, &target).or_else(|_| std::fs::copy(AGENT, &target).map(drop)).is_ok());
    assert!(std::fs::write(dir.join("agent.cmd"), "@\"%~dp0\\agent.exe\" %*\r\n").is_ok());
    let mut options = options(&dir);
    options.env_remove = vec!["PATH".into()];
    let shim = Program::new(dir.join("agent.cmd"), ["turn".to_string(), dir.to_string_lossy().into_owned()]);
    let mut client = Client::start(shim, options);
    until(&mut client, ready);
    let env = read(&dir, "env.json");
    assert_eq!(env["path"], json!(false));
    let cwd = env["cwd"].as_str().map(|cwd| std::fs::canonicalize(cwd).ok());
    assert_eq!(cwd, Some(std::fs::canonicalize(&dir).ok()));
}
