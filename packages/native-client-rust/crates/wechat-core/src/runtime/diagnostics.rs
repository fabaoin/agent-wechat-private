use super::*;
use sha2::{Digest, Sha256};

/// Whitelisted, redacted diagnostic summary for one account. It never
/// carries the account id, `ownUsername`, event payloads, error text, or
/// credential material; missing evidence is `null`, not a guessed value.
#[derive(Clone, Serialize, Deserialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeDiagnosticSummary {
    /// Stable pseudonymous account alias (`acct_` plus 16 hex digits),
    /// keyed by a per-account secret that never leaves the daemon.
    pub account_alias: String,
    /// True when the account has a validated saved login.
    pub authenticated: bool,
    /// `online`, `reconnecting`, or `disconnected`.
    pub connection_state: String,
    /// Authentication method of the newest connection event, when recorded.
    pub last_auth_method: Option<String>,
    /// Time of that authentication event, when recorded.
    pub last_auth_at: Option<String>,
    /// Source of the newest recorded rejection, when recorded.
    pub last_rejection_source: Option<String>,
    /// Service code of the newest recorded rejection, when recorded.
    #[ts(type = "number | null")]
    pub last_rejection_code: Option<i64>,
    /// Time of the newest recorded rejection, when recorded.
    pub last_rejection_at: Option<String>,
    /// Outcome of the newest recorded renewal, when recorded.
    pub renewal_outcome: Option<String>,
    /// Time of the newest recorded renewal, when recorded.
    pub renewal_at: Option<String>,
    /// True when the newest connection event says sign-in is required.
    pub auth_required: bool,
    /// Retained ClientCheck observations that matched the recorded shape.
    #[ts(type = "number")]
    pub client_check_exact_count: i64,
    /// Retained ClientCheck observations skipped for a shape mismatch.
    #[ts(type = "number")]
    pub client_check_mismatch_count: i64,
    /// Time of the newest retained ClientCheck observation, when any.
    pub client_check_last_at: Option<String>,
    /// Sync batches waiting to be projected.
    pub pending_sync_batches: usize,
    /// Sync batches currently blocked from projection.
    pub blocked_sync_batches: usize,
    /// True when a sync cursor still waits for its projection.
    pub cursor_projection_pending: bool,
    /// Oldest retained event sequence; above 1 means older evidence was
    /// trimmed. Null when the log is empty.
    #[ts(type = "number | null")]
    pub evidence_earliest_sequence: Option<i64>,
    /// Newest retained event sequence, or null when the log is empty.
    #[ts(type = "number | null")]
    pub evidence_latest_sequence: Option<i64>,
    /// Time of the oldest retained event, or null when the log is empty.
    pub evidence_earliest_at: Option<String>,
    /// True when older events were trimmed from the retained log.
    pub evidence_trimmed: bool,
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        key_block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let inner: Vec<u8> = key_block.iter().map(|byte| byte ^ 0x36).collect();
    let outer: Vec<u8> = key_block.iter().map(|byte| byte ^ 0x5c).collect();
    let inner_hash = Sha256::digest([inner.as_slice(), message].concat());
    Sha256::digest([outer.as_slice(), inner_hash.as_slice()].concat()).into()
}

impl Core {
    pub fn account_status(&self, account: &str) -> Result<Value> {
        let record = self.store.account(account)?;
        let saved = self.account_state(account).is_ok();
        let auth = saved
            && self.native_account_lease(account).is_ok()
            && self
                .store
                .runtime(account, "validated-generation")?
                .as_deref()
                == Some(self.ownership_generation.as_bytes());
        let desired = self.store.runtime(account, "desired")?.unwrap_or_default();
        let auto_connect = self.store.runtime(account, "auto-connect")?.as_deref() != Some(b"0");
        let incoming = if auth && desired == b"connected" {
            if self.push_connected(account) {
                if self.upstream.kind() == crate::upstream::UpstreamKind::Simulator {
                    "simulator_push"
                } else {
                    "native_push"
                }
            } else {
                "heartbeat_polling"
            }
        } else {
            "disconnected"
        };
        Ok(json!({
            "id": record.id,
            "ownUsername": self.profile_username(account)?,
            "storageMode": record.storage_mode,
            "schemaCompatibility": record.schema_compatibility,
            "authenticated": auth,
            "connection": if auth && desired == b"connected" {
                "online"
            } else if saved && auto_connect && desired == b"connected" {
                "reconnecting"
            } else {
                "disconnected"
            },
            "incomingTransport": incoming,
            "contactSyncReady": self.push_connected(account)
                && (self.upstream.kind() == crate::upstream::UpstreamKind::Simulator
                    || self
                        .store
                        .runtime(account, "contact-sync-ready")?
                        .as_deref()
                        == Some(self.ownership_generation.as_bytes())),
            "pendingProjectionBatches": self.store.pending_sync_count(account)?,
            "pendingCursorProjection": self.store.pending_cursor_projection(account)?,
            "pendingReadProjections": self.store.pending_reads(account)?,
            "pendingRecallProjections": self.store.pending_recall_projections(account)?,
            "pendingMessageRecalls": self.store.pending_message_recalls(account)?,
            "pendingSavedLoginProjection": self
                .store
                .runtime(account, "saved-login-projection-needed")?
                .is_some()
                || self
                    .store
                    .runtime(account, "saved-login-publication")?
                    .is_some(),
            "profileRecoveryPending": self
                .store
                .runtime(account, "profile-recovery-pending")?
                .is_some(),
            "nativeRuntime": true,
            "alias": self.store.account_alias(account)?,
            "autoConnect": auto_connect,
        }))
    }

    /// Pseudonymous alias for `account`, stable across restarts. The key is
    /// generated once, sealed by the vault, and inserted only when absent,
    /// so concurrent first requests all read back the same key.
    fn diagnostic_alias(&self, account: &str) -> Result<String> {
        const KEY: &str = "diagnostics-alias-key";
        let sealed = match self.store.runtime(account, KEY)? {
            Some(sealed) => sealed,
            None => {
                let mut secret = [0u8; 32];
                openssl::rand::rand_bytes(&mut secret)
                    .map_err(|_| anyhow::anyhow!("diagnostic alias key generation failed"))?;
                let candidate = self.vault.seal(account, KEY, &secret)?;
                self.store.put_runtime_if_absent(account, KEY, &candidate)?
            }
        };
        let secret = self.vault.open_record(account, KEY, &sealed)?;
        let mac = hmac_sha256(&secret, account.as_bytes());
        let mut alias = String::from("acct_");
        for byte in &mac[..8] {
            alias.push_str(&format!("{byte:02x}"));
        }
        Ok(alias)
    }

    pub fn diagnostic_summary(&self, account: &str) -> Result<NativeDiagnosticSummary> {
        let status = self.account_status(account)?;
        let evidence = self.store.diagnostic_evidence(account)?;
        let mut summary = NativeDiagnosticSummary {
            account_alias: self.diagnostic_alias(account)?,
            authenticated: status["authenticated"].as_bool().unwrap_or(false),
            connection_state: status["connection"]
                .as_str()
                .unwrap_or("disconnected")
                .to_owned(),
            last_auth_method: None,
            last_auth_at: None,
            last_rejection_source: None,
            last_rejection_code: None,
            last_rejection_at: None,
            renewal_outcome: None,
            renewal_at: None,
            auth_required: false,
            client_check_exact_count: evidence.client_check_exact,
            client_check_mismatch_count: evidence.client_check_mismatch,
            client_check_last_at: evidence.client_check_last_at.clone(),
            pending_sync_batches: self.store.pending_sync_count(account)?,
            blocked_sync_batches: self.store.blocked_sync_count(account)?,
            cursor_projection_pending: self.store.pending_cursor_projection(account)?,
            evidence_earliest_sequence: evidence.earliest_sequence,
            evidence_latest_sequence: evidence.latest_sequence,
            evidence_earliest_at: evidence.earliest_at.clone(),
            evidence_trimmed: evidence.earliest_sequence.is_some_and(|first| first > 1),
        };
        summary.auth_required = evidence
            .connection_events
            .first()
            .is_some_and(|(_, data)| data["state"].as_str() == Some("auth_required"));
        for (created_at, data) in &evidence.connection_events {
            if summary.last_auth_method.is_none() {
                if let Some(method) = data["authentication"].as_str() {
                    summary.last_auth_method = Some(method.to_owned());
                    summary.last_auth_at = Some(created_at.clone());
                }
            }
            if summary.last_rejection_code.is_none() {
                if let Some(code) = data["serviceCode"].as_i64() {
                    summary.last_rejection_code = Some(code);
                    summary.last_rejection_source = data["source"].as_str().map(str::to_owned);
                    summary.last_rejection_at = Some(created_at.clone());
                }
            }
            if summary.renewal_outcome.is_none() {
                if let Some(outcome) = data["renewal"]["outcome"].as_str() {
                    summary.renewal_outcome = Some(outcome.to_owned());
                    summary.renewal_at = Some(created_at.clone());
                }
            }
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::hmac_sha256;

    #[test]
    fn hmac_sha256_matches_the_rfc4231_vector() {
        let mac = hmac_sha256(&[0x0b; 20], b"Hi There");
        let hex: String = mac.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            hex,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }
}
