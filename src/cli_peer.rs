//! The CLI peer is a foreground process separate from the editor's `serve --stdio`.
mod session;
mod wire;

use std::io::{self, Write};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, watch};

use crate::protocol::POSTS;
pub(super) use session::Profile;

#[derive(Subcommand)]
pub(super) enum Chat {
    /// List rooms currently known to the foreground CLI peer (discovery is asynchronous).
    Rooms {
        /// List only muted and blocked rooms.
        #[arg(long)]
        hidden: bool,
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
    /// Change a local room preference by exact id, official name, or alias.
    RoomPref {
        room: String,
        #[command(subcommand)]
        action: RoomPrefAction,
        #[arg(long, global = true)]
        json: bool,
    },
    /// Manage this CLI profile's local filters by exact room id, name, or alias.
    Moderate {
        room: String,
        #[command(subcommand)]
        action: ModerateAction,
        #[arg(long, global = true)]
        json: bool,
    },
}

#[derive(Subcommand, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RoomPrefAction {
    /// Hide the room from the directory without preventing explicit access.
    Mute,
    /// Leave the room, end its watches, and prevent access.
    Block,
    /// Restore normal visibility and access, keeping any alias.
    Show,
    /// Set a private display name. Pass an empty string to clear it.
    Alias { text: String },
}

#[derive(Subcommand, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ModerateAction {
    /// Show this profile's effective filters for the room.
    List,
    /// Hide a sender by their 64-hex room posting key (sender_key in read --json).
    Mute {
        #[arg(value_parser = parse_key)]
        key: String,
    },
    /// Hide a sender and stop accepting or serving their posts.
    Block {
        #[arg(value_parser = parse_key)]
        key: String,
    },
    /// Remove both mute and block for a sender.
    Allow {
        #[arg(value_parser = parse_key)]
        key: String,
    },
    /// Hide message bodies containing this case-sensitive literal.
    AddWord {
        #[arg(value_parser = parse_word)]
        word: String,
    },
    /// Remove this exact literal from the body filter.
    RemoveWord {
        #[arg(value_parser = parse_word)]
        word: String,
    },
}

fn parse_key(s: &str) -> Result<String, &'static str> {
    crate::moderation::posting_key(s)
        .map(str::to_owned)
        .map_err(|e| e.text(false))
}

fn parse_word(s: &str) -> Result<String, &'static str> {
    crate::moderation::filter_word(s)
        .map(str::to_owned)
        .map_err(|e| e.text(false))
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
    Rooms {
        hidden: bool,
    },
    RoomPref {
        room: String,
        action: RoomPrefAction,
    },
    Read {
        room: String,
        limit: usize,
    },
    Send {
        room: String,
        text: String,
    },
    Watch {
        room: String,
    },
    Moderate {
        room: String,
        action: ModerateAction,
    },
}

pub(crate) struct Reply {
    pub value: Value,
    pub events: Option<WatchEvents>,
}

pub(crate) struct WatchEvents {
    pub messages: broadcast::Receiver<Arc<Value>>,
    pub current: watch::Receiver<()>,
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
            Self::Rooms { hidden, json } => (Operation::Rooms { hidden }, json),
            Self::RoomPref { room, action, json } => (Operation::RoomPref { room, action }, json),
            Self::Read { room, limit, json } => (Operation::Read { room, limit }, json),
            Self::Send { room, text, json } => (Operation::Send { room, text }, json),
            Self::Watch { room, jsonl } => (Operation::Watch { room }, jsonl),
            Self::Moderate { room, action, json } => (Operation::Moderate { room, action }, json),
        }
    }
}

pub(super) fn display(op: &Operation, value: &Value, json: bool) -> Result<()> {
    display_to(op, value, json, &mut io::stdout().lock())
}

fn display_to(op: &Operation, value: &Value, json: bool, out: &mut impl Write) -> Result<()> {
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        bail!("{error}");
    }
    if json {
        serde_json::to_writer(&mut *out, value)?;
        writeln!(out)?;
    } else {
        match op {
            Operation::Rooms { hidden } => {
                let rooms = value["rooms"].as_array().context("invalid room listing")?;
                for r in rooms {
                    let name = r["name"].as_str().context("invalid room name")?;
                    write!(out, "{}\t#", r["id"].as_str().context("invalid room id")?)?;
                    if let Some(alias) = r["alias"].as_str() {
                        write!(out, "{alias} (#{name})")?;
                    } else {
                        write!(out, "{name}")?;
                    }
                    write!(
                        out,
                        "\t{}",
                        if r["history"] == true {
                            "history"
                        } else {
                            "ephemeral"
                        }
                    )?;
                    if *hidden {
                        write!(
                            out,
                            "\t{}",
                            r["visibility"].as_str().context("invalid visibility")?
                        )?;
                    }
                    writeln!(out)?;
                }
                if rooms.is_empty() {
                    if *hidden {
                        writeln!(out, "(no muted or blocked rooms)")?;
                    } else {
                        writeln!(
                            out,
                            "(no rooms known yet; create one in `engawa web` or the browser client, check `rooms --hidden`, or wait for peer discovery)"
                        )?;
                    }
                } else {
                    writeln!(out, "(locally known rooms; discovery continues)")?;
                }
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
            Operation::Moderate { .. } | Operation::RoomPref { .. } => {
                serde_json::to_writer_pretty(&mut *out, value)?;
                writeln!(out)?;
            }
        }
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_rooms_display_explains_how_to_create_or_check_hidden_rooms() -> Result<()> {
        let empty = json!({"rooms": [], "complete": false});
        let mut buf = Vec::new();
        display_to(&Operation::Rooms { hidden: false }, &empty, false, &mut buf)?;
        let text = String::from_utf8(buf)?;
        assert!(text.contains("no rooms known yet"));
        assert!(text.contains("engawa web"));

        let mut hidden_buf = Vec::new();
        display_to(
            &Operation::Rooms { hidden: true },
            &empty,
            false,
            &mut hidden_buf,
        )?;
        assert!(String::from_utf8(hidden_buf)?.contains("no muted or blocked rooms"));

        let mut json_buf = Vec::new();
        display_to(
            &Operation::Rooms { hidden: false },
            &empty,
            true,
            &mut json_buf,
        )?;
        assert_eq!(serde_json::from_slice::<Value>(&json_buf)?, empty);
        Ok(())
    }
}
