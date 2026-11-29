use crate::tr;

use anyhow::{Context, Result, anyhow, bail, ensure};
use iroh::{EndpointAddr, EndpointId, RelayUrl, SecretKey};
use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    protocol::{Room, RoomOwner, is_hex, public_relay},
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

pub fn new_veranda(name: &str) -> Result<String> {
    #[derive(Serialize)]
    struct LobbyInvite<'a> {
        v: u8,
        kind: &'static str,
        veranda: &'a str,
        key: String,
        peer: EndpointId,
        relay: &'static str,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Owned<'a> {
        id: String,
        invite: LobbyInvite<'a>,
        host_seed: String,
    }

    ensure!(
        valid_veranda_name(name),
        tr("Invalid veranda name", "縁側の名前が正しくありません")
    );
    let mut membership = [0; 32];
    let mut host_seed = [0; 32];
    getrandom::fill(&mut membership)?;
    getrandom::fill(&mut host_seed)?;
    ensure!(
        membership != host_seed,
        tr(
            "Could not generate independent veranda keys",
            "独立した縁側の鍵を生成できません"
        )
    );
    let key = hex::encode(membership);
    let id = Scope::from_key_hex(&key)?
        .scope_id()
        .expect("private scope has an ID");
    Ok(serde_json::to_string(&Owned {
        id,
        invite: LobbyInvite {
            v: 2,
            kind: "lobby",
            veranda: name,
            key,
            peer: SecretKey::from_bytes(&host_seed).public(),
            relay: "https://aps1-1.relay.n0.iroh.link/",
        },
        host_seed: hex::encode(host_seed),
    })?)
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
    #[serde(default, deserialize_with = "present")]
    owner: Option<RoomOwner>,
}

impl<'a> Fields<'a> {
    fn parse(json: &'a str) -> Result<Self> {
        ensure!(
            json.len() <= 2048,
            tr("The invitation is too large", "招待情報が大きすぎます")
        );
        serde_json::from_str(json).map_err(|_| {
            anyhow!(tr(
                "Could not read the invitation",
                "招待情報を読み取れません"
            ))
        })
    }

    fn bootstrap(&self) -> Result<Bootstrap> {
        let scope = match (self.v, self.veranda.as_deref(), self.key) {
            (1 | 3, None, None) => Scope::Public,
            (2 | 4, Some(name), Some(key)) if valid_veranda_name(name) => Scope::from_key_hex(key)?,
            _ => bail!(tr(
                "Invalid invitation version or veranda details",
                "招待のバージョンまたは縁側の情報が正しくありません"
            )),
        };
        ensure!(
            is_hex(self.peer, 64),
            tr("Invalid destination peer ID", "接続先のピアIDが不正です")
        );
        let peer: EndpointId = self
            .peer
            .parse()
            .with_context(|| tr("Invalid destination peer ID", "接続先のピアIDが不正です"))?;
        let url: url::Url = self
            .relay
            .parse()
            .with_context(|| tr("Invalid relay URL", "リレーURLが不正です"))?;
        ensure!(
            public_relay(&url),
            tr(
                "Specify a public HTTPS relay URL",
                "公開HTTPSリレーのURLを指定してください"
            )
        );
        let relay = RelayUrl::from(url);
        Ok(Bootstrap {
            host: EndpointAddr::new(peer).with_relay_url(relay.clone()),
            relay,
            scope,
        })
    }

    fn lobby(json: &'a str) -> Result<Self> {
        let fields = Self::parse(json)?;
        ensure!(
            matches!(fields.v, 1 | 2)
                && fields.owner.is_none()
                && fields.kind == Some("lobby")
                && fields.room.is_none()
                && fields.name.is_none()
                && fields.history.is_none(),
            tr(
                "This is not a veranda invitation",
                "縁側の招待ではありません"
            )
        );
        Ok(fields)
    }
}

impl Bootstrap {
    pub fn lobby(json: &str) -> Result<Self> {
        Fields::lobby(json)?.bootstrap()
    }

    pub fn owned(json: &str, seed: &str) -> Result<(Self, SecretKey)> {
        let fields = Fields::lobby(json)?;
        let bootstrap = fields.bootstrap()?;
        ensure!(
            fields.v == 2,
            tr(
                "Only private verandas can be hosted",
                "非公開の縁側だけを主催できます"
            )
        );
        ensure!(
            is_hex(seed, 64) && fields.key != Some(seed),
            tr("Invalid hosting key", "主催端末の鍵が正しくありません")
        );
        let mut bytes = [0; 32];
        hex::decode_to_slice(seed, &mut bytes)?;
        let host = SecretKey::from_bytes(&bytes);
        ensure!(
            host.public() == bootstrap.host.id,
            tr(
                "The hosting key does not match the invitation",
                "主催端末の鍵が招待情報と一致しません"
            )
        );
        Ok((bootstrap, host))
    }
}

impl Invite {
    pub fn parse(json: &str) -> Result<Self> {
        let fields = Fields::parse(json)?;
        ensure!(
            fields.kind.is_none(),
            tr("This is not a room invitation", "部屋の招待ではありません")
        );
        ensure!(
            matches!(
                (fields.v, fields.owner.is_some()),
                (1 | 2, false) | (3 | 4, true)
            ),
            tr(
                "The invitation version does not match the room certificate",
                "招待のバージョンと管理情報が一致しません"
            )
        );
        let bootstrap = fields.bootstrap()?;
        let room = Room {
            id: fields
                .room
                .with_context(|| tr("Missing room ID", "部屋IDがありません"))?,
            name: fields
                .name
                .with_context(|| tr("Missing room name", "部屋名がありません"))?,
            history: fields
                .history
                .with_context(|| tr("Missing history policy", "履歴設定がありません"))?,
            owner: fields.owner,
        };
        ensure!(
            bootstrap.scope.accepts(&room),
            tr(
                "The room details do not match the invitation",
                "部屋名または履歴設定が招待と一致しません"
            )
        );
        ensure!(
            !room.closed(),
            tr("This room is closed", "この部屋は閉じられています")
        );
        Ok(Self { room, bootstrap })
    }
}
