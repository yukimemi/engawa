use anyhow::{Context, Result, anyhow, ensure};
use ed25519_dalek::SigningKey;
use js_sys::{Array, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::protocol::{POSTS, Record, SKEW, WEEK, is_hex};

type Position = (i64, String);

pub struct Stored {
    pub key: [u8; 32],
    pub records: Vec<Record>,
    pub floor: Option<Position>,
}

pub struct Merge {
    pub kept: bool,
    pub withdrawal: Option<Record>,
    pub floor: Option<Position>,
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = Object)]
    type Outcome;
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
    #[wasm_bindgen(catch, js_name = loadTripKey)]
    async fn load_trip_key(veranda: &str) -> Result<Uint8Array, JsValue>;
    #[wasm_bindgen(catch, js_name = loadRoom)]
    async fn load_room(room: &str, oldest: f64) -> Result<Outcome, JsValue>;
    #[wasm_bindgen(catch, js_name = putRecord)]
    async fn put_record(
        room: &str,
        id: &str,
        stamp: f64,
        dead: bool,
        wire: &str,
        oldest: f64,
        limit: u32,
    ) -> Result<Outcome, JsValue>;
}

pub(crate) fn storage_error(error: JsValue) -> anyhow::Error {
    let message = js_sys::Reflect::get(&error, &"message".into())
        .ok()
        .and_then(|value| value.as_string())
        .or_else(|| error.as_string())
        .unwrap_or_else(|| "IndexedDB の操作に失敗しました".into());
    anyhow!(message)
}

pub async fn trip_key(veranda: &str) -> Result<SigningKey> {
    let bytes = load_trip_key(veranda).await.map_err(storage_error)?;
    let mut seed = [0; 32];
    ensure!(bytes.length() == 32, "保存したトリップ鍵が不正です");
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
        "保存した履歴の境界が不正です"
    );
    Ok((stamp > now - WEEK).then_some((stamp, id)))
}

pub async fn load(room: &str, now: i64) -> Result<Stored> {
    let oldest = now - WEEK;
    let outcome = load_room(room, oldest as f64)
        .await
        .map_err(storage_error)?;
    let bytes = outcome.key();
    let mut key = [0; 32];
    ensure!(bytes.length() == 32, "保存した部屋の署名鍵が不正です");
    bytes.copy_to(&mut key);
    let floor = floor(&outcome, now)?;
    let rows = outcome.records();
    let mut records = Vec::with_capacity(rows.length() as usize);
    for value in rows.iter() {
        if let Some(wire) = value.as_string()
            && let Ok(record) = serde_json::from_str::<Record>(&wire)
            && record.verified(room, oldest, now)
            && floor.as_ref().is_none_or(|(stamp, id)| {
                record.stamp > *stamp || (record.stamp == *stamp && record.id(room) > *id)
            })
        {
            records.push(record);
        }
    }
    Ok(Stored {
        key,
        records,
        floor,
    })
}

// The caller has already verified the peer's signature or signed this record locally.
pub async fn put(room: &str, record: &Record, now: i64) -> Result<Merge> {
    let id = record.id(room);
    let oldest = now - WEEK;
    let outcome = put_record(
        room,
        &id,
        record.stamp as f64,
        record.dead(),
        &serde_json::to_string(record)?,
        oldest as f64,
        POSTS as u32,
    )
    .await
    .map_err(storage_error)?;
    let withdrawal = if let Some(wire) = outcome.withdrawal() {
        let saved: Record = serde_json::from_str(&wire).context("保存した取り消しが不正です")?;
        ensure!(
            saved.dead() && saved.verified(room, oldest, now) && saved.id(room) == id,
            "保存した取り消しを検証できません"
        );
        Some(saved)
    } else {
        None
    };
    Ok(Merge {
        kept: outcome.kept(),
        withdrawal,
        floor: floor(&outcome, now)?,
    })
}
