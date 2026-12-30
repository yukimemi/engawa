use crate::tr;

use anyhow::{Context, Result, anyhow, ensure};
use ed25519_dalek::SigningKey;
use js_sys::{Array, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::blob::{BlobKey, Kind};
use crate::history::History;
use crate::moderation::{LONG_LIMIT, LONG_MS, Rules, SHORT_LIMIT, SHORT_MS, buckets};
use crate::protocol::{DAY, MAX_BLOB_CACHE_BYTES, POSTS, Record, SKEW, WINDOW, is_hex};
use crate::thumbnail::{MAX_THUMBNAIL_CACHE_BYTES, MAX_THUMBNAIL_WIRE, Preview};

type Position = (i64, String);

#[derive(Default, serde::Deserialize)]
pub struct RoomRules {
    pub version: u64,
    pub rules: Rules,
}

impl RoomRules {
    pub async fn sync(&mut self, scope: &str, room: &str, history: bool) -> Result<(u64, bool)> {
        let state = room_state(scope, room, self.version as f64, history)
            .await
            .map_err(storage_error)?;
        let revision = state.revision() as u64;
        let Some(json) = state.patch() else {
            return Ok((revision, false));
        };
        *self = serde_json::from_str(&json)?;
        Ok((revision, true))
    }

    pub async fn change(
        &mut self,
        scope: &str,
        room: &str,
        action: &str,
        value: &str,
    ) -> Result<()> {
        loop {
            self.sync(scope, room, false).await?;
            let mut rules = self.rules.clone();
            if !rules
                .apply(action, value)
                .map_err(|e| anyhow!(e.text(crate::japanese())))?
            {
                return Ok(());
            }
            if set_rules(
                scope,
                room,
                self.version as f64,
                &serde_json::to_string(&rules)?,
            )
            .await
            .map_err(storage_error)?
            {
                self.version += 1;
                self.rules = rules;
                return Ok(());
            }
        }
    }
}

pub const ROOM_MARKS: usize = 16_384;
pub const PROFILE_MARKS: usize = 131_072;

#[derive(Clone, Copy)]
pub enum Rejection {
    Blocked,
    Rate,
    RoomFull,
    ProfileFull,
}

impl Rejection {
    pub fn message(self) -> &'static str {
        match self {
            Self::Blocked => tr(
                "Allow your posting key before posting.",
                "投稿するには自分の投稿鍵のブロックを解除してください",
            ),
            Self::Rate => tr(
                "Posting limit reached (5 per 10 seconds or 30 per 10 minutes). Wait before posting again.",
                "連続投稿の上限（10秒に5件、10分に30件）に達しました。時間をおいて投稿してください",
            ),
            Self::RoomFull => tr(
                "This room’s posting budget is full. Wait for older entries to expire.",
                "この部屋の投稿記録が上限に達しました。古い記録の期限が切れるまでお待ちください",
            ),
            Self::ProfileFull => tr(
                "This profile’s posting budget is full. Wait for older entries to expire.",
                "このプロファイルの投稿記録が上限に達しました。古い記録の期限が切れるまでお待ちください",
            ),
        }
    }
}

pub struct Stored {
    pub revision: u64,
    pub history: History,
    pub key: [u8; 32],
    pub records: Vec<Record>,
    pub floor: Option<Position>,
}

pub struct Merge {
    pub base: u64,
    pub revision: u64,
    pub history: History,
    pub kept: bool,
    pub withdrawal: Option<Record>,
    pub rejected: Option<Rejection>,
    pub floor: Option<Position>,
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = Object)]
    type Outcome;
    #[wasm_bindgen(method, getter)]
    fn base(this: &Outcome) -> f64;
    #[wasm_bindgen(method, getter)]
    fn revision(this: &Outcome) -> f64;
    #[wasm_bindgen(method, getter)]
    fn patch(this: &Outcome) -> Option<String>;
    #[wasm_bindgen(method, getter)]
    fn days(this: &Outcome) -> u32;
    #[wasm_bindgen(method, getter)]
    fn posts(this: &Outcome) -> u32;
    #[wasm_bindgen(method, getter)]
    fn key(this: &Outcome) -> Uint8Array;
    #[wasm_bindgen(method, getter)]
    fn floor(this: &Outcome) -> Option<String>;
    #[wasm_bindgen(method, getter)]
    fn records(this: &Outcome) -> Array;
    #[wasm_bindgen(method, getter)]
    fn withdrawal(this: &Outcome) -> Option<String>;
    #[wasm_bindgen(method, getter)]
    fn kept(this: &Outcome) -> bool;
    #[wasm_bindgen(method, getter)]
    fn reason(this: &Outcome) -> Option<String>;
    #[wasm_bindgen(method, getter, js_name = seedBudget)]
    fn seed_budget(this: &Outcome) -> bool;
}

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = getAvatar)]
    async fn get_avatar() -> Result<Option<String>, JsValue>;
    #[wasm_bindgen(catch, js_name = putAvatar)]
    async fn put_avatar(
        scope: &str,
        room: &str,
        author: &str,
        image: Option<String>,
    ) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = readProfiles)]
    async fn read_profiles(scope: &str, room: &str, since: f64) -> Result<Outcome, JsValue>;
    #[wasm_bindgen(catch, js_name = putProfile)]
    async fn put_profile(
        scope: &str,
        room: &str,
        local: &str,
        expected: &str,
        wire: &str,
        capacity: u32,
        own: bool,
        save_choice: bool,
    ) -> Result<f64, JsValue>;
    #[wasm_bindgen(catch, js_name = roomState)]
    async fn room_state(
        scope: &str,
        room: &str,
        since: f64,
        history: bool,
    ) -> Result<Outcome, JsValue>;
    #[wasm_bindgen(catch, js_name = setRules)]
    async fn set_rules(scope: &str, room: &str, version: f64, json: &str) -> Result<bool, JsValue>;
    #[wasm_bindgen(catch, js_name = seedBudget)]
    async fn seed_budget(
        room: &str,
        entries: &str,
        long_ms: f64,
        capacity: u32,
    ) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = loadTripKey)]
    async fn load_trip_key(veranda: &str) -> Result<Uint8Array, JsValue>;
    #[wasm_bindgen(catch, js_name = setPortableTripKey)]
    async fn set_portable_trip_key(veranda: &str, seed: Option<Uint8Array>) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = loadRoom)]
    async fn load_room(room: &str, now: f64) -> Result<Outcome, JsValue>;
    #[wasm_bindgen(catch, js_name = existingRooms)]
    async fn existing_rooms_js(rooms: Array, now: f64) -> Result<Array, JsValue>;
    #[wasm_bindgen(catch, js_name = getHistory)]
    async fn get_history() -> Result<Outcome, JsValue>;
    #[wasm_bindgen(catch, js_name = setHistory)]
    async fn set_history(days: u32, posts: u32, now: f64) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = putRecord)]
    async fn put_record(
        scope: &str,
        room: &str,
        id: &str,
        wire: &str,
        dead: bool,
        now: f64,
        limits: &[u32],
        data: Option<Uint8Array>,
        cap: u32,
        preview: Option<Uint8Array>,
        preview_cap: u32,
    ) -> Result<Outcome, JsValue>;
    #[wasm_bindgen(catch, js_name = getBlob)]
    async fn get_blob(
        scope: &str,
        room: &str,
        id: &str,
        now: f64,
        sharing: bool,
        posts: u32,
        skew: f64,
        name: &str,
    ) -> Result<Array, JsValue>;
    #[wasm_bindgen(catch, js_name = cacheBlob)]
    async fn cache_blob_js(
        scope: &str,
        room: &str,
        id: &str,
        wire: &str,
        now: f64,
        skew: f64,
        data: Uint8Array,
        cap: u32,
        name: &str,
    ) -> Result<bool, JsValue>;
    #[wasm_bindgen(catch, js_name = expireBlobs)]
    async fn expire_blobs_js(now: f64) -> Result<(), JsValue>;
}

pub(crate) fn storage_error(error: JsValue) -> anyhow::Error {
    let field = |name: &str| {
        js_sys::Reflect::get(&error, &name.into())
            .ok()
            .and_then(|value| value.as_string())
    };
    let message = match field("engawaCode").or_else(|| field("name")).as_deref() {
        Some("RoomBlocked") => crate::preferences::blocked_message(),
        Some("AvatarBlocked") => Rejection::Blocked.message(),
        Some("PrefLimit") => tr(
            "The room preference limit has been reached",
            "部屋設定の保存上限に達しました",
        ),
        Some("RoomClosed") => tr("This room is closed", "この部屋は閉じられています"),
        Some("HistoryInUse") => tr(
            "Another tab is using the history database",
            "履歴データベースが別のタブで使用中です",
        ),
        Some("HistoryAborted") => tr(
            "The storage transaction was interrupted",
            "保存処理が中断されました",
        ),
        Some("InvalidHistory") => tr(
            "The saved history settings are invalid",
            "保存した履歴設定が不正です",
        ),
        Some("InvalidKey") => tr(
            "The saved signing key is invalid",
            "保存した署名鍵が不正です",
        ),
        Some("MissingManagement") => tr(
            "Saved room management information is missing",
            "保存した部屋の管理情報が失われました",
        ),
        Some("ManagementClock") => tr(
            "Could not update room management information",
            "部屋の管理情報を更新できません",
        ),
        Some("MissingRoomKey") => tr(
            "The saved room signing key is missing",
            "保存した部屋の署名鍵が見つかりません",
        ),
        Some("QuotaExceededError") => tr(
            "Browser storage is full",
            "ブラウザーの保存容量が不足しています",
        ),
        Some("SecurityError" | "NotAllowedError" | "InvalidStateError") => tr(
            "Browser storage is unavailable. Check site data permissions.",
            "ブラウザーの保存領域を利用できません。サイトデータ設定を確認してください",
        ),
        _ => tr(
            "The IndexedDB operation failed",
            "IndexedDB の操作に失敗しました",
        ),
    };
    anyhow!(message)
}

pub async fn avatar_choice() -> Result<Option<String>> {
    get_avatar().await.map_err(storage_error)
}

pub async fn save_avatar(
    scope: &str,
    room: &str,
    author: &str,
    image: Option<String>,
) -> Result<()> {
    put_avatar(scope, room, author, image)
        .await
        .map_err(storage_error)
}

pub async fn profiles(scope: &str, room: &str, since: u64) -> Result<(u64, Option<String>)> {
    let outcome = read_profiles(scope, room, since as f64)
        .await
        .map_err(storage_error)?;
    Ok((outcome.revision() as u64, outcome.patch()))
}

pub async fn merge_profile(
    scope: &str,
    room: &str,
    local: &str,
    expected: &str,
    update: &crate::profile::Update,
    own: bool,
    save_choice: bool,
) -> Result<i64> {
    put_profile(
        scope,
        room,
        local,
        expected,
        &serde_json::to_string(update)?,
        crate::profile::MAX_PROFILES as u32,
        own,
        save_choice,
    )
    .await
    .map(|revision| revision as i64)
    .map_err(storage_error)
}

fn history(outcome: &Outcome) -> Result<History> {
    let history = History {
        days: i64::from(outcome.days()),
        posts: outcome.posts() as usize,
    };
    ensure!(
        history.valid(),
        tr(
            "The saved history settings are invalid",
            "保存した履歴設定が不正です"
        )
    );
    Ok(history)
}

pub async fn settings() -> Result<History> {
    history(&get_history().await.map_err(storage_error)?)
}

pub async fn configure(history: History) -> Result<()> {
    ensure!(
        history.valid(),
        tr(
            "Choose 7–365 days and 200–5,000 posts",
            "保存期間は7〜365日、件数は200〜5000件で指定してください"
        )
    );
    set_history(
        history.days as u32,
        history.posts as u32,
        crate::now() as f64,
    )
    .await
    .map_err(storage_error)
}

pub async fn trip_key(veranda: &str) -> Result<SigningKey> {
    let bytes = load_trip_key(veranda).await.map_err(storage_error)?;
    let mut seed = [0; 32];
    ensure!(
        bytes.length() == 32,
        tr(
            "The saved trip key is invalid",
            "保存したトリップ鍵が不正です"
        )
    );
    bytes.copy_to(&mut seed);
    Ok(SigningKey::from_bytes(&seed))
}

pub async fn set_portable_trip(veranda: &str, key: Option<&SigningKey>) -> Result<()> {
    let seed = key.map(|k| Uint8Array::from(k.as_bytes().as_slice()));
    set_portable_trip_key(veranda, seed)
        .await
        .map_err(storage_error)
}

fn floor(outcome: &Outcome, now: i64) -> Result<Option<Position>> {
    let Some(json) = outcome.floor() else {
        return Ok(None);
    };
    let (stamp, id): Position = serde_json::from_str(&json)?;
    ensure!(
        is_hex(&id, 64) && stamp <= now + SKEW,
        tr(
            "The saved history boundary is invalid",
            "保存した履歴の境界が不正です"
        )
    );
    Ok((stamp > now - WINDOW).then_some((stamp, id)))
}

pub async fn existing_rooms(ids: &[&str], now: i64) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rooms = Array::new();
    for id in ids {
        rooms.push(&JsValue::from_str(id));
    }
    let found = existing_rooms_js(rooms, now as f64)
        .await
        .map_err(storage_error)?;
    Ok(found.iter().filter_map(|v| v.as_string()).collect())
}

pub async fn load(room: &str, now: i64) -> Result<Stored> {
    let outcome = load_room(room, now as f64).await.map_err(storage_error)?;
    let history = history(&outcome)?;
    let bytes = outcome.key();
    let mut key = [0; 32];
    ensure!(
        bytes.length() == 32,
        tr(
            "The saved room signing key is invalid",
            "保存した部屋の署名鍵が不正です"
        )
    );
    bytes.copy_to(&mut key);
    let floor = floor(&outcome, now)?;
    let rows = outcome.records();
    let mut records = Vec::with_capacity(rows.length() as usize);
    for value in rows.iter() {
        if let Some(wire) = value.as_string()
            && let Ok(record) = serde_json::from_str::<Record>(&wire)
            && let age = if record.dead() {
                WINDOW
            } else {
                history.age_ms()
            }
            && record.verified(room, now - age, now)
        {
            records.push(record);
        }
    }
    if outcome.seed_budget() {
        let oldest = buckets(now - WINDOW).1;
        let marks: Vec<_> = records
            .iter()
            .filter(|r| !r.dead() && buckets(r.stamp).1 >= oldest)
            .map(|r| {
                let (short, long) = buckets(r.stamp);
                (long, &r.author, short, r.id(room))
            })
            .collect();
        seed_budget(
            room,
            &serde_json::to_string(&marks)?,
            LONG_MS as f64,
            PROFILE_MARKS as u32,
        )
        .await
        .map_err(storage_error)?;
    }
    Ok(Stored {
        revision: outcome.revision() as u64,
        history,
        key,
        records,
        floor,
    })
}

// The caller has already verified the peer's signature or signed this record locally.
pub async fn put(
    scope: &str,
    room: &str,
    record: &Record,
    now: i64,
    bytes: Option<&[u8]>,
    preview: Option<&[u8]>,
) -> Result<Merge> {
    if let Some(bytes) = bytes {
        ensure!(
            record
                .rich_data()
                .and_then(|r| r.image.as_ref())
                .is_some_and(|image| image.matches(bytes)),
            "Invalid attachment"
        );
    }
    let id = record.id(room);
    let outcome = put_record(
        scope,
        room,
        &id,
        &serde_json::to_string(record)?,
        record.dead(),
        now as f64,
        &[
            SHORT_MS as u32,
            LONG_MS as u32,
            SHORT_LIMIT as u32,
            LONG_LIMIT as u32,
            ROOM_MARKS as u32,
            PROFILE_MARKS as u32,
        ],
        bytes.map(Uint8Array::from),
        MAX_BLOB_CACHE_BYTES as u32,
        preview.map(Uint8Array::from),
        MAX_THUMBNAIL_CACHE_BYTES as u32,
    )
    .await
    .map_err(storage_error)?;
    let withdrawal = if let Some(wire) = outcome.withdrawal() {
        let saved: Record = serde_json::from_str(&wire).with_context(|| {
            tr(
                "The saved withdrawal is invalid",
                "保存した取り消しが不正です",
            )
        })?;
        ensure!(
            saved.dead() && saved.verified(room, now - WINDOW, now) && saved.id(room) == id,
            tr(
                "Could not verify the saved withdrawal",
                "保存した取り消しを検証できません"
            )
        );
        Some(saved)
    } else {
        None
    };
    Ok(Merge {
        base: outcome.base() as u64,
        revision: outcome.revision() as u64,
        history: history(&outcome)?,
        kept: outcome.kept(),
        withdrawal,
        rejected: match outcome.reason().as_deref() {
            Some("blocked") => Some(Rejection::Blocked),
            Some("rate") => Some(Rejection::Rate),
            Some("room-full") => Some(Rejection::RoomFull),
            Some("profile-full") => Some(Rejection::ProfileFull),
            None => None,
            Some(_) => anyhow::bail!(tr("Invalid admission result", "投稿判定の結果が不正です")),
        },
        floor: floor(&outcome, now)?,
    })
}

fn blob_store(kind: Kind) -> &'static str {
    match kind {
        Kind::Original => "blobs",
        Kind::Thumbnail => "thumbnails",
    }
}

fn valid_blob(kind: Kind, key: &BlobKey, author: &str, bytes: &[u8]) -> bool {
    match kind {
        Kind::Original => key.image.matches(bytes),
        Kind::Thumbnail => Preview::verified(bytes, key, author).is_some(),
    }
}

pub async fn blob(
    scope: &str,
    key: &BlobKey,
    now: i64,
    sharing: bool,
    kind: Kind,
) -> Result<Option<Vec<u8>>> {
    let row = get_blob(
        scope,
        &key.room,
        &key.post,
        now as f64,
        sharing,
        POSTS as u32,
        SKEW as f64,
        blob_store(kind),
    )
    .await
    .map_err(storage_error)?;
    let Some(wire) = row.get(0).as_string() else {
        return Ok(None);
    };
    let record: Record = serde_json::from_str(&wire)?;
    let oldest = now - if sharing { WINDOW } else { 365 * DAY };
    if !record.verified(&key.room, oldest, now)
        || record.id(&key.room) != key.post
        || record.rich_data().and_then(|r| r.image.as_ref()) != Some(&key.image)
    {
        return Ok(None);
    }
    let bytes = row.get(1).dyn_into::<Uint8Array>().map_err(storage_error)?;
    let length = bytes.length() as usize;
    if match kind {
        Kind::Original => length != key.image.size,
        Kind::Thumbnail => length > MAX_THUMBNAIL_WIRE,
    } {
        return Ok(None);
    }
    let bytes = bytes.to_vec();
    Ok(valid_blob(kind, key, &record.author, &bytes).then_some(bytes))
}

pub async fn cache_blob(
    scope: &str,
    key: &BlobKey,
    record: &Record,
    bytes: &[u8],
    now: i64,
    kind: Kind,
) -> Result<bool> {
    ensure!(
        valid_blob(kind, key, &record.author, bytes),
        "Invalid attachment"
    );
    cache_blob_js(
        scope,
        &key.room,
        &key.post,
        &serde_json::to_string(record)?,
        now as f64,
        SKEW as f64,
        Uint8Array::from(bytes),
        match kind {
            Kind::Original => MAX_BLOB_CACHE_BYTES,
            Kind::Thumbnail => MAX_THUMBNAIL_CACHE_BYTES,
        } as u32,
        blob_store(kind),
    )
    .await
    .map_err(storage_error)
}

pub async fn expire_blobs(now: i64) -> Result<()> {
    expire_blobs_js(now as f64).await.map_err(storage_error)
}
