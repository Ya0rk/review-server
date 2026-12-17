use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub request_id: Uuid,
    pub repository_id: i64,
    pub repository: String,
    pub pull_request: i64,
    pub comment_id: i64,
    pub requestor_id: i64,
    pub head_repository: String,
    pub head_sha: String,
    pub target_sha: String,
}

pub fn sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
pub(crate) fn repo(value: &str) -> bool {
    let parts: Vec<_> = value.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.len() <= 100
                && !matches!(*part, "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
        })
}
impl Request {
    pub fn valid(&self, allowed: &BTreeMap<String, String>) -> bool {
        self.request_id.get_version_num() == 4
            && allowed.get(&self.repository_id.to_string()) == Some(&self.repository)
            && repo(&self.repository)
            && repo(&self.head_repository)
            && [
                self.repository_id,
                self.pull_request,
                self.requestor_id,
                self.comment_id,
            ]
            .iter()
            .all(|value| *value > 0)
            && sha(&self.target_sha)
            && sha(&self.head_sha)
    }
}

pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
    CREATE TABLE IF NOT EXISTS reviews(
        id TEXT PRIMARY KEY, repo INTEGER NOT NULL, pr INTEGER NOT NULL, payload TEXT NOT NULL,
        state TEXT NOT NULL DEFAULT 'capturing', base TEXT, digest TEXT, error TEXT,
        attempt INTEGER NOT NULL DEFAULT 0, cancel INTEGER NOT NULL DEFAULT 0,
        created INTEGER NOT NULL DEFAULT (unixepoch()), updated INTEGER NOT NULL DEFAULT (unixepoch())
    );
    CREATE UNIQUE INDEX IF NOT EXISTS active_pr ON reviews(repo,pr) WHERE state IN ('capturing','queued','running');
    CREATE INDEX IF NOT EXISTS reviews_state ON reviews(state);
    CREATE INDEX IF NOT EXISTS reviews_updated ON reviews(updated);
    CREATE TABLE IF NOT EXISTS settings(id INTEGER PRIMARY KEY CHECK(id=1), pause TEXT, pause_until INTEGER);",
    )?;
    if !db
        .prepare("SELECT * FROM settings")?
        .column_names()
        .contains(&"pause_until")
    {
        db.execute("ALTER TABLE settings ADD COLUMN pause_until INTEGER", [])?;
    }
    db.execute(
        "INSERT OR IGNORE INTO settings(id, pause, pause_until) VALUES(1,NULL,NULL)",
        [],
    )?;
    Ok(())
}

const SELECT_INFO: &str = "SELECT payload,state,base,digest,error,attempt,created,updated,
    (SELECT pause FROM settings WHERE id=1),rowid FROM reviews";

fn decode_info(row: &rusqlite::Row<'_>) -> Result<Value> {
    let raw: String = row.get(0)?;
    let mut data: serde_json::Map<String, Value> = serde_json::from_str(&raw)?;
    for (key, idx) in [
        ("state", 1),
        ("merge_base_sha", 2),
        ("result_sha256", 3),
        ("error", 4),
        ("pause_reason", 8),
    ] {
        data.insert(key.into(), row.get::<_, Option<String>>(idx)?.into());
    }
    for (key, idx) in [("attempt", 5), ("created_at", 6), ("updated_at", 7)] {
        data.insert(key.into(), row.get::<_, i64>(idx)?.into());
    }
    Ok(Value::Object(data))
}

pub fn info(db: &Connection, id: &str) -> Result<Option<Value>> {
    let mut stmt = db.prepare_cached(&format!("{SELECT_INFO} WHERE id=?"))?;
    let mut rows = stmt.query([id])?;
    rows.next()?.map(decode_info).transpose()
}

pub fn list(db: &Connection, cursor: i64, limit: i64, state: Option<&str>) -> Result<Value> {
    let filter = if state.is_some() { "AND state=?3" } else { "" };
    let mut stmt = db.prepare_cached(&format!(
        "{SELECT_INFO} WHERE rowid>?1 {filter} ORDER BY rowid LIMIT ?2"
    ))?;
    let mut rows = match state {
        Some(state) => stmt.query(params![cursor, limit + 1, state])?,
        None => stmt.query(params![cursor, limit + 1])?,
    };
    let mut reviews = Vec::new();
    let mut last = 0i64;
    let mut next_cursor = None;
    while let Some(row) = rows.next()? {
        if reviews.len() == limit as usize {
            next_cursor = Some(last);
            break;
        }
        reviews.push(decode_info(row)?);
        last = row.get(9)?;
    }
    Ok(json!({"reviews": reviews, "next_cursor": next_cursor}))
}

pub fn submit(db: &mut Connection, req: &Request, limit: i64) -> Result<(u16, Value)> {
    let tx = db.transaction()?;
    let id = req.request_id.to_string();
    let raw = serde_json::to_string(req)?;
    if let Some(stored) = tx
        .query_row("SELECT payload FROM reviews WHERE id=?", [&id], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
    {
        return Ok(if stored == raw {
            (202, info(&tx, &id)?.context("missing review")?)
        } else {
            (409, json!({"code":"conflict"}))
        });
    }
    let active = "state IN ('capturing','queued','running')";
    if let Some(existing) = tx
        .query_row(
            &format!("SELECT id FROM reviews WHERE repo=? AND pr=? AND {active}"),
            params![req.repository_id, req.pull_request],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok((409, json!({"code":"busy","request_id":existing})));
    }
    if tx.query_row(
        &format!("SELECT count(*) FROM reviews WHERE {active}"),
        [],
        |row| row.get::<_, i64>(0),
    )? >= limit
    {
        return Ok((429, json!({"code":"queue_full"})));
    }
    tx.execute(
        "INSERT INTO reviews(id,repo,pr,payload) VALUES(?,?,?,?)",
        params![id, req.repository_id, req.pull_request, raw],
    )?;
    tx.commit()?;
    Ok((202, info(db, &id)?.context("missing review")?))
}

pub struct Pending {
    pub id: String,
    pub payload: String,
    pub state: String,
    pub base: Option<String>,
    pub updated: i64,
    pub auth_retried: bool,
}

pub fn poll(db: &Connection) -> Result<(Vec<String>, Vec<Pending>)> {
    db.execute(
        "UPDATE settings SET pause=NULL,pause_until=NULL WHERE pause='allowance' AND pause_until<=unixepoch()",
        [],
    )?;
    let cancelled = db
        .prepare_cached(
            "UPDATE reviews SET state='cancelled',error=NULL,updated=unixepoch()
         WHERE cancel=1 AND state IN ('capturing','queued') RETURNING id",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let pending = db.prepare_cached(
        "SELECT id,payload,state,base,updated,error IS 'auth_retry' FROM reviews
         WHERE state IN ('capturing','queued','running') AND (state!='queued' OR (SELECT pause FROM settings) IS NULL)
         ORDER BY CASE state WHEN 'running' THEN 0 WHEN 'capturing' THEN 1 ELSE 2 END,rowid",
    )?.query_map([], |row| Ok(Pending {
        id: row.get(0)?, payload: row.get(1)?, state: row.get(2)?, base: row.get(3)?,
        updated: row.get(4)?, auth_retried: row.get(5)?,
    }))?.collect::<rusqlite::Result<_>>()?;
    Ok((cancelled, pending))
}

pub fn claim(db: &Connection, id: &str) -> Result<bool> {
    Ok(db.execute(
        "UPDATE reviews SET state='running',attempt=attempt+1,updated=unixepoch()
         WHERE id=? AND state='queued' AND cancel=0 AND (SELECT pause FROM settings) IS NULL",
        [id],
    )? == 1)
}

pub enum Retry {
    Interrupted,
    Allowance,
    AuthRecovered,
    Authentication,
}

/// Pause and requeue atomically. A cancellation received during cleanup wins.
pub fn requeue(db: &mut Connection, id: &str, reason: Retry) -> Result<bool> {
    let tx = db.transaction()?;
    let marker = match reason {
        Retry::AuthRecovered => Some("auth_retry"),
        _ => None,
    };
    let cancelled: bool = tx.query_row(
        "UPDATE reviews SET state=CASE WHEN cancel THEN 'cancelled' ELSE 'queued' END,
         error=CASE WHEN cancel THEN NULL ELSE ? END, updated=unixepoch()
         WHERE id=? AND state='running' RETURNING cancel",
        params![marker, id],
        |row| row.get(0),
    )?;
    if !cancelled {
        match reason {
            Retry::Authentication => {
                tx.execute(
                    "UPDATE settings SET pause='authentication',pause_until=NULL",
                    [],
                )?;
            }
            Retry::Allowance => {
                tx.execute("UPDATE settings SET pause='allowance',pause_until=unixepoch()+300 WHERE pause IS NOT 'authentication'", [])?;
            }
            _ => {}
        }
    }
    tx.commit()?;
    Ok(cancelled)
}
