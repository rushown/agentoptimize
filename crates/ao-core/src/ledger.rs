use crate::db::{lock, Db};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

pub struct CommandRecord<'a> {
    pub project: &'a str,
    pub cmd: &'a str,
    pub exit_code: i32,
    pub raw_bytes: usize,
    pub out_bytes: usize,
    pub filter: Option<&'a str>,
    pub dur_ms: u64,
}

pub fn record_command(db: &Db, r: &CommandRecord) -> Result<()> {
    lock(db).execute(
        "INSERT INTO commands(ts, project, cmd, exit_code, raw_bytes, out_bytes, filter, dur_ms)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            crate::now_secs(),
            r.project,
            r.cmd.chars().take(300).collect::<String>(),
            r.exit_code,
            r.raw_bytes as i64,
            r.out_bytes as i64,
            r.filter,
            r.dur_ms as i64
        ],
    )?;
    Ok(())
}

#[derive(Default)]
pub struct RequestRecord {
    pub project: Option<String>,
    pub model_in: String,
    pub model_out: String,
    pub provider: String,
    pub status: u16,
    pub usage: crate::pricing::Usage,
    /// Tokens trimmed from this request, including earlier turns' blocks.
    pub saved_est: u64,
    /// The part of `saved_est` first sent in this request.
    pub saved_new: u64,
    pub added_est: u64,
    pub edits_saved_usd: Option<f64>,
    pub cost_usd: Option<f64>,
    pub baseline_usd: Option<f64>,
    pub routed: bool,
    pub stream: bool,
}

pub fn record_request(db: &Db, r: &RequestRecord) -> Result<()> {
    lock(db).execute(
        "INSERT INTO requests(ts, project, model_in, model_out, provider, status, input_tokens,
           output_tokens, cache_read, cache_write, saved_est, added_est, cost_usd, baseline_usd,
           routed, stream, saved_new, edits_saved_usd)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
        params![
            crate::now_secs(),
            r.project,
            r.model_in,
            r.model_out,
            r.provider,
            r.status as i64,
            r.usage.input as i64,
            r.usage.output as i64,
            r.usage.cache_read as i64,
            r.usage.cache_write as i64,
            r.saved_est as i64,
            r.added_est as i64,
            r.cost_usd,
            r.baseline_usd,
            r.routed as i64,
            r.stream as i64,
            r.saved_new as i64,
            r.edits_saved_usd
        ],
    )?;
    Ok(())
}

/// Delete usage rows older than `ttl_days` (0 keeps everything).
pub fn purge(db: &Db, ttl_days: u32) -> Result<usize> {
    if ttl_days == 0 {
        return Ok(0);
    }
    let cutoff = crate::now_secs() - i64::from(ttl_days) * 86_400;
    let conn = lock(db);
    Ok(
        conn.execute("DELETE FROM commands WHERE ts < ?1", [cutoff])?
            + conn.execute("DELETE FROM requests WHERE ts < ?1", [cutoff])?,
    )
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub commands: u64,
    pub command_raw_tokens_est: u64,
    pub command_out_tokens_est: u64,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Share of prompt tokens served from the provider cache.
    pub cache_hit_ratio: f64,
    /// Each trimmed block counted once, on the request that first carried it.
    pub tool_result_saved_tokens_est: u64,
    /// The same blocks again, on every later request that would have re-sent them.
    pub tool_result_resend_avoided_tokens_est: u64,
    pub injected_tokens_est: u64,
    pub routed_requests: u64,
    pub cost_usd: Option<f64>,
    pub routing_saved_usd: Option<f64>,
    /// Trimming minus injected blocks, at cache-aware prices. Can be negative.
    pub edits_saved_usd: Option<f64>,
}

/// Aggregate everything recorded since `since` (epoch seconds, 0 = all time).
pub fn summary(db: &Db, since: i64) -> Result<Summary> {
    let conn = lock(db);
    let mut s = Summary::default();
    let (c, raw, out): (i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(raw_bytes),0), COALESCE(SUM(out_bytes),0)
         FROM commands WHERE ts >= ?1",
        [since],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    s.commands = c as u64;
    s.command_raw_tokens_est = crate::tokens::estimate_bytes(raw as usize);
    s.command_out_tokens_est = crate::tokens::estimate_bytes(out as usize);

    #[allow(clippy::type_complexity)]
    let row: (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        Option<f64>,
        Option<f64>,
        Option<f64>,
    ) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0),
                    COALESCE(SUM(cache_read),0), COALESCE(SUM(cache_write),0),
                    COALESCE(SUM(saved_est),0), COALESCE(SUM(added_est),0),
                    COALESCE(SUM(routed),0), COALESCE(SUM(saved_new),0),
                    SUM(cost_usd), SUM(CASE WHEN routed=1 THEN baseline_usd - cost_usd END), SUM(edits_saved_usd)
             FROM requests WHERE ts >= ?1",
        [since],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
            ))
        },
    )?;
    s.requests = row.0 as u64;
    s.input_tokens = row.1 as u64;
    s.output_tokens = row.2 as u64;
    s.cache_read_tokens = row.3 as u64;
    s.cache_write_tokens = row.4 as u64;
    s.tool_result_saved_tokens_est = row.8 as u64;
    s.tool_result_resend_avoided_tokens_est = (row.5 - row.8).max(0) as u64;
    s.injected_tokens_est = row.6 as u64;
    s.routed_requests = row.7 as u64;
    s.cost_usd = row.9;
    s.routing_saved_usd = row.10;
    s.edits_saved_usd = row.11;
    let prompt = s.input_tokens + s.cache_read_tokens + s.cache_write_tokens;
    s.cache_hit_ratio = if prompt == 0 {
        0.0
    } else {
        s.cache_read_tokens as f64 / prompt as f64
    };
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_aggregates() {
        let db = crate::db::open_at(std::path::Path::new(":memory:")).unwrap();
        record_command(
            &db,
            &CommandRecord {
                project: "/p",
                cmd: "cargo test",
                exit_code: 0,
                raw_bytes: 4000,
                out_bytes: 400,
                filter: Some("cargo"),
                dur_ms: 5,
            },
        )
        .unwrap();
        record_request(
            &db,
            &RequestRecord {
                usage: crate::pricing::Usage {
                    input: 100,
                    output: 50,
                    cache_read: 900,
                    cache_write: 0,
                },
                saved_est: 300,
                saved_new: 100,
                edits_saved_usd: Some(-0.25),
                cost_usd: Some(0.5),
                ..Default::default()
            },
        )
        .unwrap();
        let s = summary(&db, 0).unwrap();
        assert_eq!(s.commands, 1);
        assert_eq!(s.command_raw_tokens_est, 1000);
        assert_eq!(s.tool_result_saved_tokens_est, 100);
        assert_eq!(s.tool_result_resend_avoided_tokens_est, 200);
        assert_eq!(s.edits_saved_usd, Some(-0.25));
        assert!((s.cache_hit_ratio - 0.9).abs() < 1e-9);

        assert_eq!(purge(&db, 1).unwrap(), 0, "recent rows stay");
        lock(&db)
            .execute_batch("UPDATE commands SET ts = 1; UPDATE requests SET ts = 1;")
            .unwrap();
        assert_eq!(purge(&db, 0).unwrap(), 0, "0 keeps everything");
        assert_eq!(purge(&db, 365).unwrap(), 2);
    }
}
