use super::*;
use serde_json::Value;

/// Read-only diagnostic evidence for one account, aggregated from its event
/// log. Event retention is a row-count cap only ([`EVENT_LIMIT`] newest
/// rows); there is no age-based expiry, so `earliest_sequence` above 1 is
/// how a reader knows older evidence was trimmed.
#[derive(Debug, Default)]
pub struct DiagnosticEvidence {
    /// Newest `account.connection` events, newest first.
    pub connection_events: Vec<(String, Value)>,
    pub client_check_exact: i64,
    pub client_check_mismatch: i64,
    pub client_check_last_at: Option<String>,
    pub earliest_sequence: Option<i64>,
    pub latest_sequence: Option<i64>,
    pub earliest_at: Option<String>,
}

impl Store {
    /// Aggregates the diagnostic evidence retained for `account`. The events
    /// table holds at most [`EVENT_LIMIT`] rows for the account, so the
    /// kind-filtered scans below are bounded by that cap and need no index.
    pub fn diagnostic_evidence(&self, account: &str) -> Result<DiagnosticEvidence> {
        self.control(account, |db| {
            let mut evidence = DiagnosticEvidence::default();
            let mut query = db.prepare(
                "SELECT created_at,data_json FROM events \
                 WHERE kind='account.connection' ORDER BY sequence DESC LIMIT 50",
            )?;
            let rows = query.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (created_at, data) = row?;
                evidence
                    .connection_events
                    .push((created_at, serde_json::from_str(&data)?));
            }
            drop(query);
            let mut query = db.prepare(
                "SELECT json_extract(data_json,'$.classification'),COUNT(*),MAX(created_at) \
                 FROM events WHERE kind='sync.client_check' GROUP BY 1",
            )?;
            let rows = query.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            for row in rows {
                let (classification, count, last_at) = row?;
                match classification.as_deref() {
                    Some("client_check_without_handler") => evidence.client_check_exact = count,
                    Some("client_check_shape_mismatch_skipped") => {
                        evidence.client_check_mismatch = count
                    }
                    _ => {}
                }
                if last_at > evidence.client_check_last_at {
                    evidence.client_check_last_at = last_at;
                }
            }
            drop(query);
            let (earliest, latest, earliest_at) = db.query_row(
                "SELECT MIN(sequence),MAX(sequence),\
                 (SELECT created_at FROM events ORDER BY sequence LIMIT 1) FROM events",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )?;
            evidence.earliest_sequence = earliest;
            evidence.latest_sequence = latest;
            evidence.earliest_at = earliest_at;
            Ok(evidence)
        })
    }

    /// Writes `value` under `key` only when the key is absent, then returns
    /// the stored value. Concurrent first writers all read back the one
    /// value that won the insert.
    pub fn put_runtime_if_absent(&self, account: &str, key: &str, value: &[u8]) -> Result<Vec<u8>> {
        anyhow::ensure!(
            key.len() <= crate::MAX_RUNTIME_KEY,
            codes::RUNTIME_KEY_TOO_LONG
        );
        self.control(account, |db| {
            db.execute(
                "INSERT OR IGNORE INTO runtime VALUES(?1,?2)",
                params![key, value],
            )?;
            Ok(
                db.query_row("SELECT value FROM runtime WHERE key=?1", [key], |row| {
                    row.get(0)
                })?,
            )
        })
    }
}
