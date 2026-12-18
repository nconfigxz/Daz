use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::events::{now_ms, Event, EventKind};
use crate::ids::SessionId;

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id         TEXT PRIMARY KEY,
    title      TEXT NOT NULL DEFAULT '',
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL,
    pinned     INTEGER NOT NULL DEFAULT 0,
    archived   INTEGER NOT NULL DEFAULT 0,
    size_bytes INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS events (
    session_id TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    ts_ms      INTEGER NOT NULL,
    kind       TEXT NOT NULL,
    data       TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);
CREATE TABLE IF NOT EXISTS kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS notes (
    session_id TEXT NOT NULL,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL,
    PRIMARY KEY (session_id, key)
);
"#;

/// A session row as returned by [`Db::list_sessions`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub pinned: bool,
    pub archived: bool,
    pub size_bytes: i64,
}

/// Embedded SQLite database (WAL mode). All access is serialized behind a
/// mutex: operations are short, and this keeps every caller's code simple
/// and correct. Long-running work (agent loop, HTTP) lives outside.
pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    /// Open (creating if needed) the database at `path`.
    pub fn open(path: &Path) -> CoreResult<Db> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::configure(conn)
    }

    /// In-memory database, mainly for tests.
    pub fn open_in_memory() -> CoreResult<Db> {
        Self::configure(Connection::open_in_memory()?)
    }

    fn configure(conn: Connection) -> CoreResult<Db> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.execute_batch(SCHEMA_V1)?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    /// Create a session and append its `SessionStarted` event atomically.
    pub fn create_session(&self, title: &str) -> CoreResult<SessionId> {
        let id = SessionId::new();
        let now = now_ms();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO sessions (id, title, created_ms, updated_ms) VALUES (?1, ?2, ?3, ?3)",
            params![id.0, title, now],
        )?;
        let ev = Event::new(
            0,
            EventKind::SessionStarted {
                title: title.to_string(),
            },
        );
        tx.execute(
            "INSERT INTO events (session_id, seq, ts_ms, kind, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id.0,
                ev.seq,
                ev.ts_ms,
                ev.kind.tag(),
                serde_json::to_string(&ev.kind)?
            ],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn list_sessions(&self, include_archived: bool) -> CoreResult<Vec<SessionRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, created_ms, updated_ms, pinned, archived, size_bytes
             FROM sessions
             WHERE (?1 = 1 OR archived = 0)
             ORDER BY pinned DESC, updated_ms DESC",
        )?;
        let rows = stmt
            .query_map(params![if include_archived { 1 } else { 0 }], |r| {
                Ok(SessionRow {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    created_ms: r.get(2)?,
                    updated_ms: r.get(3)?,
                    pinned: r.get::<_, i64>(4)? != 0,
                    archived: r.get::<_, i64>(5)? != 0,
                    size_bytes: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn touch_session(conn: &Connection, id: &str) -> CoreResult<()> {
        conn.execute(
            "UPDATE sessions SET updated_ms = ?1 WHERE id = ?2",
            params![now_ms(), id],
        )?;
        Ok(())
    }

    /// Append an event, assigning the next sequence number for the session.
    pub fn append_event(&self, session: &SessionId, kind: EventKind) -> CoreResult<Event> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let seq: u64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq) + 1, 0) FROM events WHERE session_id = ?1",
                params![session.0],
                |r| r.get(0),
            )
            .map_err(CoreError::from)?;
        let ev = Event::new(seq, kind);
        tx.execute(
            "INSERT INTO events (session_id, seq, ts_ms, kind, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session.0,
                ev.seq,
                ev.ts_ms,
                ev.kind.tag(),
                serde_json::to_string(&ev.kind)?
            ],
        )?;
        Self::touch_session(&tx, &session.0)?;
        tx.commit()?;
        Ok(ev)
    }

    /// Read events with `seq >= from_seq`, oldest first, up to `limit`.
    pub fn get_events(
        &self,
        session: &SessionId,
        from_seq: u64,
        limit: u32,
    ) -> CoreResult<Vec<Event>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT seq, ts_ms, data FROM events
             WHERE session_id = ?1 AND seq >= ?2
             ORDER BY seq ASC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![session.0, from_seq as i64, limit], |r| {
                let seq: u64 = r.get(0)?;
                let ts_ms: i64 = r.get(1)?;
                let data: String = r.get(2)?;
                let kind: EventKind = serde_json::from_str(&data).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                Ok(Event { seq, ts_ms, kind })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn latest_seq(&self, session: &SessionId) -> CoreResult<u64> {
        let conn = self.conn.lock().unwrap();
        let seq: Option<i64> = conn
            .query_row(
                "SELECT MAX(seq) FROM events WHERE session_id = ?1",
                params![session.0],
                |r| r.get(0),
            )
            .optional()?;
        Ok(seq.unwrap_or(-1).max(0) as u64)
    }

    pub fn set_session_title(&self, session: &SessionId, title: &str) -> CoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET title = ?1 WHERE id = ?2",
            params![title, session.0],
        )?;
        Ok(())
    }

    pub fn set_session_flags(
        &self,
        session: &SessionId,
        pinned: bool,
        archived: bool,
    ) -> CoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET pinned = ?1, archived = ?2 WHERE id = ?3",
            params![pinned as i64, archived as i64, session.0],
        )?;
        Ok(())
    }

    /// Delete a session and everything attached to it.
    pub fn delete_session(&self, session: &SessionId) -> CoreResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM events WHERE session_id = ?1",
            params![session.0],
        )?;
        tx.execute(
            "DELETE FROM notes WHERE session_id = ?1",
            params![session.0],
        )?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![session.0])?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_session_size(&self, session: &SessionId, size_bytes: i64) -> CoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET size_bytes = ?1 WHERE id = ?2",
            params![size_bytes, session.0],
        )?;
        Ok(())
    }

    // ---- key/value config store ----

    pub fn set_kv(&self, key: &str, value: &impl Serialize) -> CoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    pub fn get_kv(&self, key: &str) -> CoreResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let v: Option<String> = conn
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(v)
    }

    pub fn delete_kv(&self, key: &str) -> CoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
        Ok(())
    }

    // ---- agent memory notes ----

    pub fn set_note(&self, session: &SessionId, key: &str, value: &str) -> CoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO notes (session_id, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id, key) DO UPDATE SET value = excluded.value",
            params![session.0, key, value],
        )?;
        Ok(())
    }

    pub fn get_note(&self, session: &SessionId, key: &str) -> CoreResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let v: Option<String> = conn
            .query_row(
                "SELECT value FROM notes WHERE session_id = ?1 AND key = ?2",
                params![session.0, key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v)
    }

    pub fn list_notes(&self, session: &SessionId) -> CoreResult<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT key, value FROM notes WHERE session_id = ?1 ORDER BY key ASC")?;
        let rows = stmt
            .query_map(params![session.0], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventKind;

    fn db() -> Db {
        Db::open_in_memory().unwrap()
    }

    #[test]
    fn session_lifecycle_and_event_ordering() {
        let d = db();
        let s = d.create_session("Neon runner").unwrap();
        for i in 0..5u64 {
            d.append_event(
                &s,
                EventKind::MessageDelta {
                    text: format!("chunk {i}"),
                },
            )
            .unwrap();
        }
        let events = d.get_events(&s, 0, 100).unwrap();
        assert_eq!(events.len(), 6);
        assert_eq!(events[0].seq, 0);
        assert_eq!(events[5].seq, 5);
        assert!(matches!(events[0].kind, EventKind::SessionStarted { .. }));
        assert_eq!(d.latest_seq(&s).unwrap(), 5);

        // from_seq paging
        let page = d.get_events(&s, 3, 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].seq, 3);
    }

    #[test]
    fn sessions_are_listed_pinned_first_then_recency() {
        let d = db();
        let a = d.create_session("a").unwrap();
        let b = d.create_session("b").unwrap();
        let c = d.create_session("c").unwrap();
        d.set_session_flags(&a, true, false).unwrap();
        let rows = d.list_sessions(false).unwrap();
        assert_eq!(rows[0].id, a.0);
        assert!(rows[1..].iter().any(|r| r.id == b.0) && rows[1..].iter().any(|r| r.id == c.0));
    }

    #[test]
    fn delete_cascades() {
        let d = db();
        let s = d.create_session("x").unwrap();
        d.append_event(
            &s,
            EventKind::Error {
                message: "boom".into(),
            },
        )
        .unwrap();
        d.set_note(&s, "style", "pixel art").unwrap();
        d.delete_session(&s).unwrap();
        assert!(d.get_events(&s, 0, 10).unwrap().is_empty());
        assert!(d.list_notes(&s).unwrap().is_empty());
        assert!(d.list_sessions(true).unwrap().is_empty());
    }

    #[test]
    fn kv_and_notes_roundtrip() {
        let d = db();
        d.set_kv("settings", &serde_json::json!({"theme": "dark"}))
            .unwrap();
        let raw = d.get_kv("settings").unwrap().unwrap();
        assert_eq!(raw, r#"{"theme":"dark"}"#);
        d.delete_kv("settings").unwrap();
        assert!(d.get_kv("settings").unwrap().is_none());

        let s = d.create_session("n").unwrap();
        d.set_note(&s, "tone", "arcade").unwrap();
        d.set_note(&s, "art", "neon").unwrap();
        assert_eq!(d.get_note(&s, "tone").unwrap().unwrap(), "arcade");
        let notes = d.list_notes(&s).unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].0, "art");
    }

    #[test]
    fn event_kind_survives_storage_roundtrip() {
        let d = db();
        let s = d.create_session("rt").unwrap();
        let kind = EventKind::ToolCallFinished {
            call_id: "c9".into(),
            ok: false,
            output: "file not found".into(),
            truncated: false,
            duration_ms: 12,
        };
        d.append_event(&s, kind.clone()).unwrap();
        let ev = d.get_events(&s, 1, 1).unwrap().pop().unwrap();
        assert_eq!(ev.kind, kind);
    }
}
