use anyhow::{Context, Result, anyhow, bail, ensure};
use iroh::{EndpointAddr, EndpointId, RelayUrl};
use serde::{Deserialize, Deserializer};

use crate::{
    protocol::{Room, is_hex, public_relay},
    scope::{Scope, valid_veranda_name},
};

pub struct Bootstrap {
    pub host: EndpointAddr,
    pub relay: RelayUrl,
    pub scope: Scope,
}

pub struct Invite {
    pub room: Room,
    pub bootstrap: Bootstrap,
}

// Missing optional fields are distinct from explicitly supplied null values.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields<'a> {
    v: u8,
    peer: &'a str,
    relay: &'a str,
    #[serde(default, deserialize_with = "present")]
    veranda: Option<String>,
    #[serde(default, deserialize_with = "present")]
    key: Option<&'a str>,
    #[serde(default, deserialize_with = "present")]
    kind: Option<&'a str>,
    #[serde(default, deserialize_with = "present")]
    room: Option<String>,
    #[serde(default, deserialize_with = "present")]
    name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    history: Option<bool>,
}

impl<'a> Fields<'a> {
    fn parse(json: &'a str) -> Result<Self> {
        ensure!(json.len() <= 2048, "招待情報が大きすぎます");
        serde_json::from_str(json).map_err(|_| anyhow!("招待情報を読み取れません"))
    }

    fn bootstrap(&self) -> Result<Bootstrap> {
        let scope = match (self.v, self.veranda.as_deref(), self.key) {
            (1, None, None) => Scope::Public,
            (2, Some(name), Some(key)) if valid_veranda_name(name) => Scope::from_key_hex(key)?,
            _ => bail!("招待のバージョンまたは縁側の情報が正しくありません"),
        };
        ensure!(is_hex(self.peer, 64), "接続先のピアIDが不正です");
        let peer: EndpointId = self.peer.parse().context("接続先のピアIDが不正です")?;
        let url: url::Url = self.relay.parse().context("リレーURLが不正です")?;
        ensure!(public_relay(&url), "公開HTTPSリレーのURLを指定してください");
        let relay = RelayUrl::from(url);
        Ok(Bootstrap {
            host: EndpointAddr::new(peer).with_relay_url(relay.clone()),
            relay,
            scope,
        })
    }
}

impl Bootstrap {
    pub fn lobby(json: &str) -> Result<Self> {
        let fields = Fields::parse(json)?;
        ensure!(
            fields.kind == Some("lobby")
                && fields.room.is_none()
                && fields.name.is_none()
                && fields.history.is_none(),
            "ロビーの招待ではありません"
        );
        fields.bootstrap()
    }
}

impl Invite {
    pub fn parse(json: &str) -> Result<Self> {
        let fields = Fields::parse(json)?;
        ensure!(fields.kind.is_none(), "部屋の招待ではありません");
        let bootstrap = fields.bootstrap()?;
        let room = Room {
            id: fields.room.context("部屋IDがありません")?,
            name: fields.name.context("部屋名がありません")?,
            history: fields.history.context("履歴設定がありません")?,
        };
        ensure!(
            bootstrap.scope.accepts(&room),
            "部屋名または履歴設定が招待と一致しません"
        );
        Ok(Self { room, bootstrap })
    }
}
