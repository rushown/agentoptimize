//! Content-addressed store for original text that was shortened before it
//! reached the model. Lets the agent retrieve exactly what was omitted.

use crate::db::{lock, Db};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};

/// Store `content`; returns its id (first 16 hex chars of SHA-256).
pub fn put(db: &Db, kind: &str, content: &str) -> Result<String> {
    let id = crate::sha256_hex(content.as_bytes())[..16].to_string();
    lock(db).execute(
        // Still referenced by a live conversation: keep it from expiring (at most
        // one write a day per blob).
        "INSERT INTO blobs(id, created, kind, bytes, content) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET created = excluded.created
         WHERE excluded.created > created + 86400",
        params![id, crate::now_secs(), kind, content.len() as i64, content],
    )?;
    Ok(id)
}

pub fn get(db: &Db, id: &str) -> Result<Option<String>> {
    Ok(lock(db)
        .query_row("SELECT content FROM blobs WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?)
}

/// Delete blobs older than `ttl_days`, then evict oldest until under `max_mb`.
pub fn purge(db: &Db, ttl_days: u32, max_mb: u64) -> Result<usize> {
    let conn = lock(db);
    let cutoff = crate::now_secs() - i64::from(ttl_days) * 86_400;
    let mut removed = conn.execute("DELETE FROM blobs WHERE created < ?1", [cutoff])?;
    let cap = (max_mb * 1024 * 1024) as i64;
    loop {
        let total: i64 =
            conn.query_row("SELECT COALESCE(SUM(bytes),0) FROM blobs", [], |r| r.get(0))?;
        if total <= cap {
            break;
        }
        let n = conn.execute(
            "DELETE FROM blobs WHERE id IN (SELECT id FROM blobs ORDER BY created ASC LIMIT 50)",
            [],
        )?;
        if n == 0 {
            break;
        }
        removed += n;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_dedupe() {
        let db = crate::db::open_at(std::path::Path::new(":memory:")).unwrap();
        let a = put(&db, "t", "hello").unwrap();
        let b = put(&db, "t", "hello").unwrap();
        assert_eq!(a, b);
        assert_eq!(get(&db, &a).unwrap().as_deref(), Some("hello"));
        assert!(get(&db, "missing").unwrap().is_none());
    }

    #[test]
    fn storing_again_postpones_expiry() {
        let db = crate::db::open_at(std::path::Path::new(":memory:")).unwrap();
        for text in ["used", "unused"] {
            put(&db, "t", text).unwrap();
        }
        lock(&db)
            .execute("UPDATE blobs SET created = created - 10 * 86400", [])
            .unwrap();
        let id = put(&db, "t", "used").unwrap();
        assert_eq!(purge(&db, 7, 100).unwrap(), 1);
        assert!(get(&db, &id).unwrap().is_some());
    }

    #[test]
    fn purge_enforces_size_cap() {
        let db = crate::db::open_at(std::path::Path::new(":memory:")).unwrap();
        for i in 0..5 {
            put(&db, "t", &format!("{i}{}", "x".repeat(400_000))).unwrap();
        }
        let removed = purge(&db, 7, 1).unwrap();
        assert!(removed >= 2);
    }
}
