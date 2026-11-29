use crate::tr;

use anyhow::{Context, Result, anyhow, ensure};
use ed25519_dalek::SigningKey;
use js_sys::{Array, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::history::History;
use crate::protocol::{Record, SKEW, WEEK, is_hex};

type Position = (i64, String);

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
}

#[wasm_bindgen(module = "/src/storage.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = roomRevision)]
    async fn room_revision(room: &str) -> Result<f64, JsValue>;
    #[wasm_bindgen(catch, js_name = loadTripKey)]
    async fn load_trip_key(veranda: &str) -> Result<Uint8Array, JsValue>;
    #[wasm_bindgen(catch, js_name = loadRoom)]
    async fn load_room(room: &str, now: f64) -> Result<Outcome, JsValue>;
    #[wasm_bindgen(catch, js_name = getHistory)]
    async fn get_history() -> Result<Outcome, JsValue>;
    #[wasm_bindgen(catch, js_name = setHistory)]
    async fn set_history(days: u32, posts: u32, now: f64) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = putRecord)]
    async fn put_record(
        room: &str,
        id: &str,
        stamp: f64,
        dead: bool,
        wire: &str,
        now: f64,
    ) -> Result<Outcome, JsValue>;
}

pub async fn revision(room: &str) -> Result<u64> {
    Ok(room_revision(room).await.map_err(storage_error)? as u64)
}

pub(crate) fn storage_error(error: JsValue) -> anyhow::Error {
    let field = |name: &str| {
        js_sys::Reflect::get(&error, &name.into())
            .ok()
            .and_then(|value| value.as_string())
    };
    let message = match field("engawaCode").or_else(|| field("name")).as_deref() {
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
    Ok((stamp > now - WEEK).then_some((stamp, id)))
}

pub async fn load(room: &str, now: i64) -> Result<Stored> {
    let outcome = load_room(room, now as f64).await.map_err(storage_error)?;
    let history = history(&outcome)?;
    let oldest = now - history.age_ms();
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
            && record.verified(room, oldest, now)
            && (!record.dead() || record.stamp > now - WEEK)
        {
            records.push(record);
        }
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
pub async fn put(room: &str, record: &Record, now: i64) -> Result<Merge> {
    let id = record.id(room);
    let outcome = put_record(
        room,
        &id,
        record.stamp as f64,
        record.dead(),
        &serde_json::to_string(record)?,
        now as f64,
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
            saved.dead() && saved.verified(room, now - WEEK, now) && saved.id(room) == id,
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
        floor: floor(&outcome, now)?,
    })
}
