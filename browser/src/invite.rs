use anyhow::{Context, Result, ensure};
use iroh::{EndpointAddr, EndpointId, RelayUrl};
use serde::Deserialize;

use crate::protocol::{Room, is_hex, public_relay};

pub struct Bootstrap {
    pub host: EndpointAddr,
    pub relay: RelayUrl,
}

pub struct Invite {
    pub room: Room,
    pub bootstrap: Bootstrap,
}

fn fields<'a, T: Deserialize<'a>>(json: &'a str) -> Result<T> {
    ensure!(json.len() <= 2048, "招待情報が大きすぎます");
    serde_json::from_str(json).context("招待情報を読み取れません")
}

impl Bootstrap {
    fn new(v: u8, peer: &str, relay: &str) -> Result<Self> {
        ensure!(v == 1, "この招待のバージョンには対応していません");
        ensure!(is_hex(peer, 64), "接続先のピアIDが不正です");
        let peer: EndpointId = peer.parse().context("接続先のピアIDが不正です")?;
        let url: url::Url = relay.parse().context("リレーURLが不正です")?;
        ensure!(public_relay(&url), "公開HTTPSリレーのURLを指定してください");
        let relay = RelayUrl::from(url);
        Ok(Self {
            host: EndpointAddr::new(peer).with_relay_url(relay.clone()),
            relay,
        })
    }

    pub fn lobby(json: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields<'a> {
            v: u8,
            kind: &'a str,
            peer: &'a str,
            relay: &'a str,
        }
        let fields: Fields = fields(json)?;
        ensure!(fields.kind == "lobby", "公開ロビーの招待ではありません");
        Self::new(fields.v, fields.peer, fields.relay)
    }
}

impl Invite {
    pub fn parse(json: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            v: u8,
            room: String,
            name: String,
            history: bool,
            peer: String,
            relay: String,
        }
        let fields: Fields = fields(json)?;
        let room = Room {
            id: fields.room,
            name: fields.name,
            history: fields.history,
        };
        ensure!(
            room.consistent(),
            "部屋名または履歴設定が招待と一致しません"
        );
        let bootstrap = Bootstrap::new(fields.v, &fields.peer, &fields.relay)?;
        Ok(Self { room, bootstrap })
    }
}
