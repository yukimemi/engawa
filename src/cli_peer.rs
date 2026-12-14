//! The CLI peer is a foreground process separate from the editor's `serve --stdio`.
mod session;
mod wire;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, watch};

use crate::protocol::{MAX_IMAGE_BYTES, POSTS, PostImage, RichInput, UploadImage};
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
        #[arg(default_value = "")]
        text: String,
        /// Reply to the message with this ID.
        #[arg(long)]
        reply_to: Option<String>,
        /// Repost the message with this ID.
        #[arg(long)]
        repost_of: Option<String>,
        /// Mention a room posting key; repeat for multiple people.
        #[arg(long)]
        mention: Vec<String>,
        /// Attach a PNG, JPEG, GIF or WebP image (up to 10 MiB), removing metadata.
        #[arg(long)]
        image: Option<PathBuf>,
        /// Share this attachment unchanged, including its metadata.
        #[arg(long, requires = "image")]
        keep_image_metadata: bool,
        #[arg(long)]
        json: bool,
    },
    /// Save a visible message's image to a new local file.
    Image {
        room: String,
        id: String,
        #[arg(long)]
        out: PathBuf,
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
        #[serde(default)]
        rich: RichInput,
    },
    Image {
        room: String,
        id: String,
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

fn read_image(path: &Path) -> Result<UploadImage> {
    ensure!(
        fs::metadata(path)?.is_file(),
        "image must be a regular file"
    );
    let file = File::open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_IMAGE_BYTES as u64,
        "image must be a regular file of at most 10 MiB"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    UploadImage::from_bytes(&bytes)
}

pub(super) fn save_image(path: &Path, value: Value) -> Result<()> {
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        bail!("{error}");
    }
    let image: UploadImage = serde_json::from_value(value)?;
    let bytes = image.bytes()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&bytes)?;
    file.persist_noclobber(path)
        .context("cannot save image without overwriting")?;
    Ok(())
}

fn display_refs(out: &mut impl Write, rich: &Value) -> Result<()> {
    for (field, label) in [("reply_to", "reply to"), ("repost_of", "repost of")] {
        if let Some(id) = rich[field].as_str() {
            writeln!(out, "  [{label} {id}]")?;
        }
    }
    if let Some(mentions) = rich["mentions"].as_array() {
        for key in mentions.iter().filter_map(Value::as_str) {
            writeln!(out, "  [mention {key}]")?;
        }
    }
    Ok(())
}

impl Chat {
    fn split(self) -> Result<(Operation, bool, Option<PathBuf>)> {
        let (op, json) = match self {
            Self::Rooms { hidden, json } => (Operation::Rooms { hidden }, json),
            Self::RoomPref { room, action, json } => (Operation::RoomPref { room, action }, json),
            Self::Read { room, limit, json } => (Operation::Read { room, limit }, json),
            Self::Send {
                room,
                text,
                reply_to,
                repost_of,
                mention,
                image,
                keep_image_metadata,
                json,
            } => {
                let image = image
                    .as_deref()
                    .map(|path| {
                        let UploadImage { mime, data } = read_image(path)?;
                        Ok::<_, anyhow::Error>(PostImage {
                            mime,
                            data,
                            keep_metadata: keep_image_metadata,
                        })
                    })
                    .transpose()?;
                let rich = RichInput {
                    reply_to,
                    repost_of,
                    mentions: mention,
                    image,
                };
                (Operation::Send { room, text, rich }, json)
            }
            Self::Image { room, id, out } => {
                return Ok((Operation::Image { room, id }, false, Some(out)));
            }
            Self::Watch { room, jsonl } => (Operation::Watch { room }, jsonl),
            Self::Moderate { room, action, json } => (Operation::Moderate { room, action }, json),
        };
        Ok((op, json, None))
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
                    if m["mentioned"] == true {
                        writeln!(out, "  [mentions you]")?;
                    }
                    let rich = &m["rich"];
                    display_refs(out, rich)?;
                    if let Some(image) = rich.get("image") {
                        writeln!(
                            out,
                            "  [image {} ({} bytes), id {} — use `engawa image ROOM ID --out PATH`]",
                            image["mime"].as_str().unwrap_or_default(),
                            image["size"],
                            m["id"].as_str().unwrap_or_default()
                        )?;
                    }
                }
                writeln!(out, "(local snapshot; peer history may be incomplete)")?;
            }
            Operation::Send { .. } => {
                writeln!(out, "Queued locally; peer delivery is not confirmed.")?
            }
            Operation::Image { .. } => unreachable!("image export is handled by the CLI session"),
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
    fn cli_image_send_cannot_be_accepted_by_a_legacy_peer() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.gif");
        let mut tagged =
            STANDARD.decode("R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==")?;
        tagged.pop();
        tagged.extend_from_slice(b"\x21\xfe\x07private\0\x3b");
        fs::write(&source, &tagged)?;

        for keep_image_metadata in [false, true] {
            let (op, _, _) = Chat::Send {
                room: "test".into(),
                text: "attachment".into(),
                reply_to: None,
                repost_of: None,
                mention: vec![],
                image: Some(source.clone()),
                keep_image_metadata,
                json: false,
            }
            .split()?;
            let mut request = serde_json::to_value(op)?;

            // Older peers decode this field as UploadImage and reject unknown fields.
            let image = request.pointer_mut("/rich/image").unwrap();
            let Err(error) = serde_json::from_value::<UploadImage>(image.clone()) else {
                panic!("legacy peer could publish an image without honoring its metadata policy");
            };
            assert!(error.to_string().contains("unknown field `keep_metadata`"));

            image.as_object_mut().unwrap().remove("keep_metadata");
            let legacy: UploadImage = serde_json::from_value(image.take())?;
            assert_eq!(legacy.bytes()?, tagged);
        }
        Ok(())
    }

    #[test]
    fn image_export_never_overwrites_and_upload_reads_are_bounded() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.gif");
        let output = dir.path().join("output.gif");
        let bytes =
            STANDARD.decode("R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==")?;
        fs::write(&source, &bytes)?;
        let image = read_image(&source)?;
        save_image(&output, serde_json::to_value(&image)?)?;
        assert_eq!(fs::read(&output)?, bytes);
        fs::write(&output, b"keep this")?;
        assert!(save_image(&output, serde_json::to_value(&image)?).is_err());
        assert_eq!(fs::read(&output)?, b"keep this");
        let too_large = File::options().write(true).open(&source)?;
        too_large.set_len(MAX_IMAGE_BYTES as u64 + 1)?;
        assert!(read_image(&source).is_err());
        Ok(())
    }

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
