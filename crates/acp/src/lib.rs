//! The client side of the [Agent Client Protocol](https://agentclientprotocol.com) (ACP), version 1:
//! a coding agent the user already has is started as a child process and spoken to in JSON-RPC 2.0,
//! one message per line over its standard input and output. No window toolkit and no async runtime.
//!
//! [`Client`] holds one agent and one conversation. [`Client::start`] starts the program, the caller
//! calls [`Client::poll`] from its own loop (it never blocks) and reads the [`Event`]s, and
//! [`Client::close`] or dropping the client ends the agent and every process it started.
//!
//! The client offers the agent no file system and no terminal: it reaches the app only through the
//! MCP servers the caller gives in [`Options::mcp_servers`]. [`discover`] finds the agents installed
//! on this computer, [`message`] is the wire format and [`lines`] the bounded line reader.
//!
//! Ported from SolidCraft's in-app agent chat; see the crate's `NOTICE`.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod client;
pub mod discover;
pub mod lines;
pub mod message;
mod process;
mod program;

pub use client::{AgentInfo, Cause, Client, Event, Failure, Limits, Options, Refused, State, TurnEnd};
pub use program::{Program, ProgramError, find_program, search_dirs, search_dirs_in};
