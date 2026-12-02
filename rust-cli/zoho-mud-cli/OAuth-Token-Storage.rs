use fjall::PartitionHandle;
use rand::Rng;
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio::time::sleep;

pub const DRAFTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("offline_drafts");
pub const DLQ_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("dlq_drafts");
pub const PLAYER_STATE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("player_state");
pub const AUTH_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("zoho_auth");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZohoOAuthRecord {
    pub accounts_url: String,   // e.g. "https://accounts.zoho.com"
    pub api_domain: String,     // e.g. "https://www.zohoapis.com"
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub access_token: Option<String>,
    pub expires_at_ms: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BackoffState {
    pub consecutive_failures: u32,
    pub next_allowed_at_ms: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub timestamp_ms: u128,
    pub draft_id: u64,
    pub outcome: String,
    pub zoho_entity_id: Option<String>,
}

pub struct AuthAndBackoffWorker {
    pub redb: Arc<Database>,
    pub audit_log: PartitionHandle,
    pub http: reqwest::Client,
    pub org_id: String,
    pub refresh_lock: Arc<Mutex<()>>,
}

impl AuthAndBackoffWorker {
    pub fn load_oauth(&self) -> Result<ZohoOAuthRecord, anyhow::Error> {
        let read_txn = self.redb.begin_read()?;
        let tbl = read_txn.open_table(AUTH_TABLE)?;
        let raw = tbl
            .get("zoho_books_oauth")?
            .ok_or_else(|| anyhow::anyhow!("missing zoho_books_oauth in redb"))?;
        Ok(postcard::from_bytes(raw.value())?)
    }

    pub fn save_oauth(&self, record: &ZohoOAuthRecord) -> Result<(), anyhow::Error> {
        let bytes = postcard::to_allocvec(record)?;
        let write_txn = self.redb.begin_write()?;
        {
            let mut tbl = write_txn.open_table(AUTH_TABLE)?;
            tbl.insert("zoho_books_oauth", bytes.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Returns a valid access token, refreshing via Zoho OAuth if missing or near expiry.
    /// Set `force_refresh = true` if a request receives HTTP 401.
    pub async fn get_access_token(&self, force_refresh: bool) -> Result<(String, String), anyhow::Error> {
        let _guard = self.refresh_lock.lock().await;
        let now = now_ms();
        let mut oauth = self.load_oauth()?;

        // Refresh 60s before expiration to avoid mid-flight token expiration
        let needs_refresh = force_refresh
            || oauth.access_token.is_none()
            || now.saturating_add(60_000) >= oauth.expires_at_ms;

        if !needs_refresh {
            return Ok((
                oauth.access_token.unwrap_or_default(),
                oauth.api_domain.clone(),
            ));
        }

        let token_url = format!("{}/oauth/v2/token", oauth.accounts_url.trim_end_matches('/'));
        let resp = self
            .http
            .post(&token_url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", oauth.client_id.as_str()),
                ("client_secret", oauth.client_secret.as_str()),
                ("refresh_token", oauth.refresh_token.as_str()),
            ])
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Zoho OAuth refresh failed ({status}): {body}");
        }

        let json: serde_json::Value = resp.json().await?;
        let new_access = json["access_token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing access_token in Zoho OAuth response"))?
            .to_string();
        let expires_in_secs = json["expires_in"].as_u64().unwrap_or(3600);
        if let Some(domain) = json["api_domain"].as_str() {
            oauth.api_domain = domain.to_string();
        }
        // Zoho occasionally rotates refresh_token; persist if returned
        if let Some(rotated_rt) = json["refresh_token"].as_str() {
            if !rotated_rt.is_empty() {
                oauth.refresh_token = rotated_rt.to_string();
            }
        }

        oauth.access_token = Some(new_access.clone());
        oauth.expires_at_ms = now + (expires_in_secs as u128 * 1000);
        self.save_oauth(&oauth)?;

        Ok((new_access, oauth.api_domain))
    }

    pub fn load_backoff(&self) -> Result<BackoffState, anyhow::Error> {
        let read_txn = self.redb.begin_read()?;
        let tbl = read_txn.open_table(PLAYER_STATE_TABLE)?;
        match tbl.get("sync_backoff")? {
            Some(v) => Ok(postcard::from_bytes(v.value())?),
            None => Ok(BackoffState::default()),
        }
    }

    pub fn save_backoff(&self, state: &BackoffState) -> Result<(), anyhow::Error> {
        let bytes = postcard::to_allocvec(state)?;
        let write_txn = self.redb.begin_write()?;
        {
            let mut tbl = write_txn.open_table(PLAYER_STATE_TABLE)?;
            tbl.insert("sync_backoff", bytes.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Computes exponential backoff with jitter: base * 2^failures, capped at 300s.
    pub fn register_failure_and_backoff(&self, draft_id: u64, reason: &str) -> Result<u64, anyhow::Error> {
        let now = now_ms();
        let mut backoff = self.load_backoff()?;
        backoff.consecutive_failures = backoff.consecutive_failures.saturating_add(1);

        let exp_secs = 5u64.saturating_mul(1u64 << backoff.consecutive_failures.min(6));
        let capped_secs = exp_secs.min(300);
        let jitter_ms: u64 = rand::thread_rng().gen_range(0..=1500);
        let delay_ms = (capped_secs * 1000) + jitter_ms;

        backoff.next_allowed_at_ms = now + (delay_ms as u128);
        self.save_backoff(&backoff)?;

        let mut key = Vec::with_capacity(24);
        key.extend_from_slice(&now.to_be_bytes());
        key.extend_from_slice(&draft_id.to_be_bytes());
        let event = AuditEvent {
            timestamp_ms: now,
            draft_id,
            outcome: format!(
                "BACKOFF #{} ({}ms): {reason}",
                backoff.consecutive_failures, delay_ms
            ),
            zoho_entity_id: None,
        };
        self.audit_log.insert(key, postcard::to_allocvec(&event)?)?;

        Ok(delay_ms)
    }

    pub fn reset_backoff(&self) -> Result<(), anyhow::Error> {
        let mut backoff = self.load_backoff()?;
        if backoff.consecutive_failures > 0 || backoff.next_allowed_at_ms > 0 {
            backoff.consecutive_failures = 0;
            backoff.next_allowed_at_ms = 0;
            self.save_backoff(&backoff)?;
        }
        Ok(())
    }

    pub async fn wait_if_backed_off(&self) -> Result<(), anyhow::Error> {
        let backoff = self.load_backoff()?;
        let now = now_ms();
        if backoff.next_allowed_at_ms > now {
            let wait_ms = (backoff.next_allowed_at_ms - now) as u64;
            sleep(Duration::from_millis(wait_ms)).await;
        }
        Ok(())
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
