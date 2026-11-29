//! The CLI peer is a foreground process separate from the editor's `serve --stdio`.
mod session;
mod wire;

use std::io::{self, Write};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::protocol::POSTS;
pub(super) use session::Profile;

#[derive(Subcommand)]
pub(super) enum Chat {
    /// List rooms currently known to the foreground CLI peer (discovery is asynchronous).
    Rooms {
        #[arg(long)]
        json: bool,
    },
    /// Join a known room and read the latest locally visible messages, oldest first.
    Read {
        room: String,
        #[arg(long, default_value = "20", value_parser = parse_limit)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Queue one message locally. Success does not imply that another peer received it.
    Send {
        room: String,
        text: String,
        #[arg(long)]
        json: bool,
    },
    /// Stream a room snapshot followed by new message and removal events until interrupted.
    Watch {
        room: String,
        #[arg(long, required = true)]
        jsonl: bool,
    },
}

fn parse_limit(s: &str) -> Result<usize, String> {
    s.parse::<usize>()
        .ok()
        .filter(|n| (1..=POSTS).contains(n))
        .ok_or_else(|| format!("limit must be between 1 and {POSTS}"))
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Operation {
    Rooms,
    Read { room: String, limit: usize },
    Send { room: String, text: String },
    Watch { room: String },
}

pub(crate) struct Reply {
    pub value: Value,
    pub events: Option<broadcast::Receiver<Arc<Value>>>,
}

impl Reply {
    pub fn one(value: Value) -> Self {
        Self {
            value,
            events: None,
        }
    }
}

impl Chat {
    fn split(self) -> (Operation, bool) {
        match self {
            Self::Rooms { json } => (Operation::Rooms, json),
            Self::Read { room, limit, json } => (Operation::Read { room, limit }, json),
            Self::Send { room, text, json } => (Operation::Send { room, text }, json),
            Self::Watch { room, jsonl } => (Operation::Watch { room }, jsonl),
        }
    }
}

pub(super) fn display(op: &Operation, value: &Value, json: bool) -> Result<()> {
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        bail!("{error}");
    }
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut out, value)?;
        writeln!(out)?;
    } else {
        match op {
            Operation::Rooms => {
                for r in value["rooms"].as_array().context("invalid room listing")? {
                    writeln!(
                        out,
                        "{}\t#{}\t{}",
                        r["id"].as_str().unwrap_or_default(),
                        r["name"].as_str().unwrap_or_default(),
                        if r["history"] == true {
                            "history"
                        } else {
                            "ephemeral"
                        }
                    )?;
                }
                writeln!(out, "(locally known rooms; discovery continues)")?;
            }
            Operation::Read { .. } => {
                for m in value["messages"].as_array().context("invalid snapshot")? {
                    writeln!(
                        out,
                        "{}: {}",
                        m["author"].as_str().unwrap_or("Anonymous"),
                        m["text"].as_str().unwrap_or_default()
                    )?;
                }
                writeln!(out, "(local snapshot; peer history may be incomplete)")?;
            }
            Operation::Send { .. } => {
                writeln!(out, "Queued locally; peer delivery is not confirmed.")?
            }
            Operation::Watch { .. } => ensure!(false, "watch requires --jsonl"),
        }
    }
    out.flush()?;
    Ok(())
}
