use anyhow::{Context, Result, ensure};
use iroh::{EndpointAddr, EndpointId, RelayUrl};
use serde::Deserialize;

use crate::protocol::{Room, is_hex, public_relay};

pub struct Invite {
    pub room: Room,
    pub host: EndpointAddr,
    pub relay: RelayUrl,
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
        ensure!(json.len() <= 2048, "招待情報が大きすぎます");
        let fields: Fields = serde_json::from_str(json).context("招待情報を読み取れません")?;
        ensure!(fields.v == 1, "この招待のバージョンには対応していません");
        let room = Room {
            id: fields.room,
            name: fields.name,
            history: fields.history,
        };
        ensure!(
            room.consistent(),
            "部屋名または履歴設定が招待と一致しません"
        );
        ensure!(is_hex(&fields.peer, 64), "接続先のピアIDが不正です");
        let peer: EndpointId = fields.peer.parse().context("接続先のピアIDが不正です")?;
        let url: url::Url = fields.relay.parse().context("リレーURLが不正です")?;
        ensure!(public_relay(&url), "公開HTTPSリレーのURLを指定してください");
        let relay = RelayUrl::from(url);
        Ok(Self {
            room,
            host: EndpointAddr::new(peer).with_relay_url(relay.clone()),
            relay,
        })
    }
}
