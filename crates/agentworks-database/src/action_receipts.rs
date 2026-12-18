//! Bounded retry receipts for human-invoked actions. Inputs are digests; operation
//! results contain only session IDs and acknowledgement flags, never queue text.
use crate::{Result, Store, content_hash};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub const RECOVERY_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const FUTURE_SKEW_MS: i64 = 5 * 60 * 1000;
const MAX_RECEIPTS: i64 = 1000;
const MAX_RECEIPT_BYTES: i64 = 16 * 1024;
const MAX_TOTAL_BYTES: i64 = 8 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 2048;
const UNFINISHED: &str =
    "Action is running or was interrupted. Inspect completed operations before invoking it again.";

/// Timestamp is part of the request's identity, so an expired ID stays expired
/// after its receipt is deleted. Changing the timestamp creates a new invocation.
fn issued_at(id: &str) -> std::result::Result<i64, &'static str> {
    let (stamp, nonce) = id
        .split_once(':')
        .ok_or("Action request IDs must be timestamp:nonce")?;
    let stamp: i64 = stamp
        .parse()
        .map_err(|_| "Invalid action request timestamp")?;
    if stamp <= 0
        || id.len() > 100
        || nonce.is_empty()
        || nonce.len() > 64
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("Invalid action request ID");
    }
    Ok(stamp)
}
fn expired_at(id: &str, now: i64) -> std::result::Result<bool, &'static str> {
    let stamp = issued_at(id)?;
    if stamp > now.saturating_add(FUTURE_SKEW_MS) {
        return Err("Action request timestamp is in the future");
    }
    Ok(stamp <= now.saturating_sub(RECOVERY_WINDOW_MS))
}
pub fn request_expired(id: &str) -> std::result::Result<bool, &'static str> {
    expired_at(id, crate::store::now_ms())
}
fn clip(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
/// A receipt is deliberately smaller than the values returned to a running script.
/// Retrying needs effect identities and status, not session metadata or prompts.
pub fn compact(result: &Value) -> Result<Value> {
    let status = result["status"]
        .as_str()
        .filter(|s| ["interrupted", "succeeded", "failed"].contains(s))
        .ok_or("Invalid action receipt status")?;
    let operations = result["operations"]
        .as_array()
        .ok_or("Invalid action receipt operations")?;
    if operations.len() > 16 {
        return Err("At most 16 receipt operations".into());
    }
    let mut summaries = Vec::new();
    for operation in operations {
        let kind = operation["kind"]
            .as_str()
            .ok_or("Missing receipt operation kind")?;
        let id = operation
            .get("sessionId")
            .and_then(Value::as_str)
            .or_else(|| operation["result"]["id"].as_str())
            .ok_or("Missing receipt session ID")?;
        if id.is_empty() || id.len() > 128 {
            return Err("Invalid receipt session ID".into());
        }
        let value = match kind {
            "create_session" => json!({"id": id}),
            "attach_pr" => json!({"ok": true}),
            "queue_input" => json!({"accepted": true}),
            _ => return Err("Invalid receipt operation kind".into()),
        };
        summaries.push(json!({"kind": kind, "sessionId": id, "result": value}));
    }
    Ok(
        json!({"status":status,"operations":summaries,"error":result["error"].as_str().map(|s|clip(s,MAX_ERROR_BYTES))}),
    )
}
fn unfinished() -> Value {
    json!({"status":"interrupted","operations":[],"error":UNFINISHED})
}
fn prune(db: &Connection, now: i64) -> rusqlite::Result<usize> {
    db.execute(
        "DELETE FROM action_runs WHERE created<=?1",
        [now.saturating_sub(RECOVERY_WINDOW_MS)],
    )
}
// Each unfinished receipt reserves its maximum size before effects run. Final
// receipts release unused bytes. Saving an in-flight result can never overrun
// the admission budget just because another invocation was accepted meanwhile.
fn usage(db: &Connection) -> rusqlite::Result<(i64, i64)> {
    db.query_row("SELECT COUNT(*),COALESCE(SUM(CASE WHEN json_extract(result,'$.status')='interrupted' THEN MAX(?1,LENGTH(CAST(request_id AS BLOB))+LENGTH(CAST(payload AS BLOB))+LENGTH(CAST(result AS BLOB))) ELSE LENGTH(CAST(request_id AS BLOB))+LENGTH(CAST(payload AS BLOB))+LENGTH(CAST(result AS BLOB)) END),0) FROM action_runs",[MAX_RECEIPT_BYTES],|r|Ok((r.get(0)?,r.get(1)?)))
}

/// Upgrade receipts from the unmerged prototype and remove expired data on open.
/// Legacy non-timestamp IDs can no longer be invoked, so dropping them is safe.
pub(crate) fn initialize(db: &Connection) -> Result<()> {
    let now = crate::store::now_ms();
    prune(db, now)?;
    let ids = db
        .prepare("SELECT request_id FROM action_runs")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        if issued_at(&id).is_err() {
            db.execute("DELETE FROM action_runs WHERE request_id=?1", [id])?;
            continue;
        }
        let (payload, result): (String, String) = db.query_row(
            "SELECT payload,result FROM action_runs WHERE request_id=?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let digest = if payload.len() == 64 && payload.bytes().all(|b| b.is_ascii_hexdigit()) {
            payload
        } else {
            content_hash(&payload)
        };
        let summary = serde_json::from_str(&result)
            .ok()
            .and_then(|value| compact(&value).ok())
            .unwrap_or_else(unfinished);
        if (id.len() + digest.len() + summary.to_string().len()) as i64 > MAX_RECEIPT_BYTES {
            return Err("Existing action receipt exceeds storage bound".into());
        }
        db.execute(
            "UPDATE action_runs SET payload=?2,result=?3 WHERE request_id=?1",
            params![id, digest, summary.to_string()],
        )?;
    }
    let (count, bytes) = usage(db)?;
    if count > MAX_RECEIPTS || bytes > MAX_TOTAL_BYTES {
        return Err("Existing action receipts exceed storage capacity".into());
    }
    Ok(())
}

impl Store {
    pub fn prune_action_runs(&self) -> Result<usize> {
        Ok(prune(&self.connection, crate::store::now_ms())?)
    }
    /// Reserve before effects. Existing receipts always remain readable at capacity.
    pub fn begin_action_run(&self, id: &str, payload: &str) -> Result<Option<Value>> {
        self.begin_action_run_at(id, payload, crate::store::now_ms())
    }
    fn begin_action_run_at(&self, id: &str, payload: &str, now: i64) -> Result<Option<Value>> {
        if expired_at(id, now)? {
            return Err(
                "Action recovery window expired; inspect previous effects before a new invocation"
                    .into(),
            );
        }
        let digest = content_hash(payload);
        let tx = self.connection.unchecked_transaction()?;
        prune(&tx, now)?;
        let prior: Option<(String, String)> = tx
            .query_row(
                "SELECT payload,result FROM action_runs WHERE request_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((previous, result)) = prior {
            if previous != digest {
                return Err("Action request ID is already bound to different inputs".into());
            }
            tx.commit()?;
            return Ok(Some(serde_json::from_str(&result)?));
        }
        let (count, bytes) = usage(&tx)?;
        if count >= MAX_RECEIPTS || bytes + MAX_RECEIPT_BYTES > MAX_TOTAL_BYTES {
            return Err("Action receipt capacity reached; retry after older receipts expire. No action was started.".into());
        }
        tx.execute(
            "INSERT INTO action_runs(request_id,payload,result,created) VALUES(?1,?2,?3,?4)",
            params![id, digest, unfinished().to_string(), issued_at(id)?],
        )?;
        tx.commit()?;
        Ok(None)
    }
    pub fn save_action_run(&self, id: &str, result: &Value) -> Result<Value> {
        let summary = compact(result)?;
        let text = summary.to_string();
        if (id.len() + 64 + text.len()) as i64 > MAX_RECEIPT_BYTES {
            return Err("Action receipt exceeds 16 KB".into());
        }
        let tx = self.connection.unchecked_transaction()?;
        let prior: String = tx.query_row(
            "SELECT result FROM action_runs WHERE request_id=?1",
            [id],
            |r| r.get(0),
        )?;
        let previous: Value = serde_json::from_str(&prior)?;
        if previous["status"] != "interrupted" {
            if previous != summary {
                return Err("Completed action receipts are immutable".into());
            }
        } else {
            tx.execute(
                "UPDATE action_runs SET result=?2 WHERE request_id=?1",
                params![id, text],
            )?;
        }
        tx.commit()?;
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const NOW: i64 = 1_800_000_000_000;
    fn id(name: &str) -> String {
        format!("{NOW}:{name}")
    }
    fn success() -> Value {
        json!({"status":"succeeded","operations":[]})
    }

    #[test]
    fn bindings_are_digests_and_receipts_do_not_retain_form_or_queue_text() {
        let db = Store::memory().unwrap();
        let id = id("digest");
        let private = "private form text and PR metadata";
        assert!(db.begin_action_run_at(&id, private, NOW).unwrap().is_none());
        let digest: String = db
            .connection
            .query_row(
                "SELECT payload FROM action_runs WHERE request_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(digest, content_hash(private));
        assert!(!digest.contains(private));
        assert!(db.begin_action_run_at(&id, "changed", NOW).is_err());
        let raw = json!({"status":"succeeded","operations":[{"kind":"create_session","result":{"id":"s","title":private,"description":private}},{"kind":"queue_input","sessionId":"s","result":{"queue":[{"text":private}]}}]});
        let saved = db.save_action_run(&id, &raw).unwrap();
        assert_eq!(saved["operations"][0]["result"], json!({"id":"s"}));
        assert!(!saved.to_string().contains(private));
        assert_eq!(
            db.begin_action_run_at(&id, private, NOW).unwrap().unwrap(),
            saved
        );
        assert!(
            db.save_action_run(&id, &json!({"status":"failed","operations":[]}))
                .is_err()
        );
    }
    #[test]
    fn expiry_prunes_data_without_allowing_the_same_request_to_run_again() {
        let db = Store::memory().unwrap();
        let id = id("expired");
        db.begin_action_run_at(&id, "payload", NOW).unwrap();
        db.save_action_run(&id, &success()).unwrap();
        let expired = NOW + RECOVERY_WINDOW_MS;
        assert_eq!(prune(&db.connection, expired).unwrap(), 1);
        assert!(db.begin_action_run_at(&id, "payload", expired).is_err());
        assert_eq!(usage(&db.connection).unwrap(), (0, 0));
        assert!(
            db.begin_action_run_at(&format!("{expired}:new"), "payload", expired)
                .unwrap()
                .is_none()
        );
        assert!(expired_at(&format!("{}:future", NOW + FUTURE_SKEW_MS + 1), NOW).is_err());
        assert!(
            db.begin_action_run_at("legacy-random-id", "payload", NOW)
                .is_err()
        );
    }
    #[test]
    fn count_admission_preserves_retryable_receipts_and_recovers_after_expiry() {
        let db = Store::memory().unwrap();
        for n in 0..MAX_RECEIPTS {
            let key = id(&format!("count-{n}"));
            db.begin_action_run_at(&key, "payload", NOW).unwrap();
            db.save_action_run(&key, &success()).unwrap();
        }
        assert!(
            db.begin_action_run_at(&id("overflow"), "payload", NOW)
                .is_err()
        );
        assert_eq!(
            db.begin_action_run_at(&id("count-0"), "payload", NOW)
                .unwrap()
                .unwrap()["status"],
            "succeeded"
        );
        let next = NOW + RECOVERY_WINDOW_MS;
        assert!(
            db.begin_action_run_at(&format!("{next}:after-expiry"), "payload", next)
                .unwrap()
                .is_none()
        );
        assert_eq!(usage(&db.connection).unwrap().0, 1);
    }
    #[test]
    fn byte_budget_reserves_space_for_all_in_flight_results() {
        let db = Store::memory().unwrap();
        let count = MAX_TOTAL_BYTES / MAX_RECEIPT_BYTES;
        for n in 0..count {
            db.begin_action_run_at(&id(&format!("bytes-{n}")), "payload", NOW)
                .unwrap();
        }
        assert_eq!(usage(&db.connection).unwrap().1, MAX_TOTAL_BYTES);
        assert!(
            db.begin_action_run_at(&id("overflow"), "payload", NOW)
                .is_err()
        );
        // Finalizing releases only that receipt's unused reservation; no active
        // receipt is evicted to admit another invocation.
        db.save_action_run(&id("bytes-0"), &success()).unwrap();
        assert!(db.begin_action_run_at(&id("more"), "payload", NOW).is_err());
        db.save_action_run(&id("bytes-1"), &success()).unwrap();
        assert!(
            db.begin_action_run_at(&id("more"), "payload", NOW)
                .unwrap()
                .is_none()
        );
        assert!(
            db.begin_action_run_at(&id("bytes-2"), "payload", NOW)
                .unwrap()
                .is_some()
        );
        assert!(usage(&db.connection).unwrap().1 <= MAX_TOTAL_BYTES);
    }
    #[test]
    fn large_results_are_summarized_and_receipt_errors_are_utf8_bounded() {
        let db = Store::memory().unwrap();
        let id = id("large");
        db.begin_action_run_at(&id, "payload", NOW).unwrap();
        let raw = json!({"status":"failed","error":"🦀".repeat(10000),"operations":[{"kind":"queue_input","sessionId":"s","result":{"queue":["private text".repeat(100000)]}}]});
        let result = db.save_action_run(&id, &raw).unwrap();
        assert!(result["error"].as_str().unwrap().len() <= MAX_ERROR_BYTES);
        assert!((id.len() + 64 + result.to_string().len()) as i64 <= MAX_RECEIPT_BYTES);
        assert!(!result.to_string().contains("private text"));
        let oversized = json!({"status":"failed","operations":[{"kind":"create_session","sessionId":"s".repeat(129)}]});
        assert!(db.save_action_run(&id, &oversized).is_err());
    }
    #[test]
    fn initialization_prunes_expired_and_legacy_records_and_compacts_prototype_data() {
        let db = Store::memory().unwrap();
        let now = crate::store::now_ms();
        let current = format!("{now}:prototype");
        let raw = json!({"status":"succeeded","operations":[{"kind":"create_session","result":{"id":"s","title":"private prototype title"}}]});
        for (id, created) in [
            ("legacy".to_owned(), now),
            (
                format!("{}:expired", now - RECOVERY_WINDOW_MS),
                now - RECOVERY_WINDOW_MS,
            ),
            (current.clone(), now),
        ] {
            db.connection
                .execute(
                    "INSERT INTO action_runs VALUES(?1,'private prototype payload',?2,?3)",
                    params![id, raw.to_string(), created],
                )
                .unwrap();
        }
        initialize(&db.connection).unwrap();
        assert_eq!(usage(&db.connection).unwrap().0, 1);
        let (payload, result): (String, String) = db
            .connection
            .query_row(
                "SELECT payload,result FROM action_runs WHERE request_id=?1",
                [&current],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(payload, content_hash("private prototype payload"));
        assert!(!result.contains("private prototype"));
    }
}
