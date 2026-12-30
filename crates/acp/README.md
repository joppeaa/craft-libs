# craft-acp

`craft-acp` is the client side of the [Agent Client Protocol](https://agentclientprotocol.com) (ACP): an app starts a coding agent the user already has (Claude Code, Codex, OpenCode) as a child process and speaks to it in JSON-RPC 2.0, one message per line over standard input and output. It has no window code and no async runtime.

**Protocol version 1**, checked against the published schema release `schema-v1.39.1`. One name is outside that schema: `session/set_model` with the `models` field of `session/new`, used only for an agent that offers no `model` config option.

**Native only.** It starts processes.

## Use

```rust,no_run
use craft_acp::{Client, Event, Options, discover, message::ClientInfo};

let Some(agent) = discover::discover(std::time::Duration::from_secs(5)).into_iter().next() else { return };
let info = ClientInfo { name: "app".into(), title: "App".into(), version: "1.0".into() };
// The agent works in an empty folder of the app's own. It reaches the app only through the MCP
// servers in `options.mcp_servers`.
let folder = std::env::temp_dir().join("app-agent");
let _ = std::fs::create_dir_all(&folder);
let options = Options::new(info, folder);
let mut client = Client::start(agent.program, options);
loop {
    for event in client.poll() {
        if let Event::Message(block) = event {
            println!("{block:?}");
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
}
```

`Client` holds one agent and one conversation. `poll` never blocks; `prompt`, `cancel`, `answer_permission`, `set_model`, `set_level`, `authenticate` and `close` return at once. Limits are checked and a dead agent is noticed in `poll`, so call it now and then even with a `wake` callback.

## Boundaries

- Never crashes on what an agent says: no panics, no `unsafe`, lists and texts are bounded.
- One message per line, at most 8 MiB and 64 levels deep. A line that cannot be read is reported with its number and ends nothing. The last 64 KiB of standard error are kept for a failure.
- The client offers no file system and no terminal. Any such request is answered with "method not found". The agent reaches the app only through the MCP servers in `Options::mcp_servers`.
- Claude Code's built-in tools are closed in `session/new` (only `ExitPlanMode` is left) and only the given MCP servers are taken. It is told to keep no transcript of the session on disk, and to run no hooks of the user's settings or plugins; the user's model and sign-in stay. Other agents ignore these options; give every agent an empty working folder.
- A program is started directly, never through a shell. npm's `.cmd` shim is read and the node script or program it names is started; a script of any other shape is refused.
- The agent's end: its input is closed, then after the grace time its whole process tree is ended (`%SystemRoot%\System32\taskkill.exe /T /F` on Windows, its process group on Unix). On Windows `taskkill` finds children through their living parent, so what an agent that ended by itself left running is not reached; a job object would need `unsafe`.
- No login file is ever opened; discovery only says whether it stands there.

## Modules

| Module | Role |
|---|---|
| `lib` | `Client`, `Options`, `Limits`, `State`, `Event`, `Program` |
| `message` | the typed wire format, unknown fields ignored and unknown kinds kept as `Other` |
| `lines` | the bounded line reader |
| `discover` | the known agents, where they are looked up, their versions and login files |

The envelopes use [`craft-jsonrpc`](../jsonrpc/README.md) for reading lines and for errors. Its `process` serves requests and rejects responses, so a client tells the incoming messages apart itself.

## Tests

The tests run against a scripted agent, the `craft-acp-test-agent` binary (`tests/agent/scripted.rs`): a turn, a permission question, sign-in, a hang, garbage, a line too long, a crash and a child of its own. No test starts a real agent or uses the network.

## Origin

Ported from SolidCraft's in-app agent chat, MIT OR Apache-2.0; see [NOTICE](NOTICE).
