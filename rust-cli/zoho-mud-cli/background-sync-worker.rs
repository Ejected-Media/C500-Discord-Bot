use fjall::{Keyspace, PartitionHandle};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio::time::sleep;

pub const DRAFTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("offline_drafts");
pub const DLQ_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("dlq_drafts");
pub const PLAYER_STATE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("player_state");

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum DraftKind {
    ForgeInvoice,
    TitheExpense,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum DraftStatus {
    Pending,
    InFlight { lease_until_ms: u128 },
    Rejected { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineDraft {
    pub id: u64,
    pub kind: DraftKind,
    pub organization_id: String,
    pub payload_json: String,
    pub status: DraftStatus,
    pub attempts: u32,
    pub xp_reward: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub timestamp_ms: u128,
    pub draft_id: u64,
    pub kind: DraftKind,
    pub outcome: String,
    pub zoho_entity_id: Option<String>,
}

pub struct SyncWorker {
    pub redb: Arc<Database>,
    pub audit_partition: PartitionHandle,
    pub keyspace: Keyspace,
    pub http: reqwest::Client,
    pub api_base: String,
    pub org_id: String,
    pub lock: Arc<Mutex<()>>,
}

impl SyncWorker {
    pub async fn run_loop(self: Arc<Self>, interval: Duration) {
        loop {
            let _ = self.drain_once(10).await;
            sleep(interval).await;
        }
    }

    pub async fn drain_once(&self, batch_limit: usize) -> Result<usize, anyhow::Error> {
        let _guard = self.lock.lock().await;
        let now = now_ms();
        let mut claimed: Vec<OfflineDraft> = Vec::new();

        // 1. Claim pending (or expired-lease) drafts in an ACID redb write tx
        {
            let write_txn = self.redb.begin_write()?;
            {
                let mut table = write_txn.open_table(DRAFTS_TABLE)?;
                let mut updates: Vec<(u64, OfflineDraft)> = Vec::new();

                for entry in table.iter()? {
                    let (k, v) = entry?;
                    let mut draft: OfflineDraft = postcard::from_bytes(v.value())?;
                    let can_claim = match draft.status {
                        DraftStatus::Pending => true,
                        DraftStatus::InFlight { lease_until_ms } => now > lease_until_ms,
                        DraftStatus::Rejected { .. } => false,
                    };

                    if can_claim && updates.len() < batch_limit {
                        draft.status = DraftStatus::InFlight {
                            lease_until_ms: now + 30_000,
                        };
                        updates.push((k.value(), draft));
                    }
                }

                for (id, draft) in updates {
                    let bytes = postcard::to_allocvec(&draft)?;
                    table.insert(id, bytes.as_slice())?;
                    claimed.push(draft);
                }
            }
            write_txn.commit()?;
        }

        let mut synced_count = 0;

        // 2. Dispatch each claimed draft to Zoho Books and persist result + fjall audit event
        for mut draft in claimed {
            match self.dispatch_to_zoho(&draft).await {
                Ok(zoho_id) => {
                    self.complete_success(&draft, zoho_id).await?;
                    synced_count += 1;
                }
                Err(SyncOutcome::Transient(err_msg)) => {
                    draft.attempts += 1;
                    draft.status = DraftStatus::Pending;
                    self.record_transient_retry(&draft, &err_msg)?;
                }
                Err(SyncOutcome::Permanent(reason)) => {
                    draft.attempts += 1;
                    draft.status = DraftStatus::Rejected {
                        reason: reason.clone(),
                    };
                    self.move_to_dlq(&draft, &reason)?;
                }
            }
        }

        Ok(synced_count)
    }

    async fn dispatch_to_zoho(&self, draft: &OfflineDraft) -> Result<String, SyncOutcome> {
        let endpoint = match draft.kind {
            DraftKind::ForgeInvoice => "invoices",
            DraftKind::TitheExpense => "expenses",
        };
        let url = format!(
            "{}/books/v4/{}?organization_id={}",
            self.api_base.trim_end_matches('/'),
            endpoint,
            draft.organization_id
        );

        let resp = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .body(draft.payload_json.clone())
            .send()
            .await
            .map_err(|e| SyncOutcome::Transient(e.to_string()))?;

        let status = resp.status();
        if status.is_success() {
            let body: serde_json::Value = resp
                .json()
                .await
                .unwrap_or_else(|_| serde_json::json!({}));
            let entity_id = body
                .pointer("/invoice/invoice_id")
                .or_else(|| body.pointer("/expense/expense_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("zoho_ok")
                .to_string();
            Ok(entity_id)
        } else if status.as_u16() == 429 || status.is_server_error() {
            Err(SyncOutcome::Transient(format!("HTTP {status}")))
        } else {
            let text = resp.text().await.unwrap_or_default();
            Err(SyncOutcome::Permanent(format!("HTTP {status}: {text}")))
        }
    }

    async fn complete_success(
        &self,
        draft: &OfflineDraft,
        zoho_id: String,
    ) -> Result<(), anyhow::Error> {
        let write_txn = self.redb.begin_write()?;
        {
            let mut drafts = write_txn.open_table(DRAFTS_TABLE)?;
            drafts.remove(draft.id)?;
        }
        write_txn.commit()?;

        self.append_audit(AuditEvent {
            timestamp_ms: now_ms(),
            draft_id: draft.id,
            kind: draft.kind.clone(),
            outcome: format!("SYNCED (+{} XP)", draft.xp_reward),
            zoho_entity_id: Some(zoho_id),
        })?;
        Ok(())
    }

    fn record_transient_retry(
        &self,
        draft: &OfflineDraft,
        err_msg: &str,
    ) -> Result<(), anyhow::Error> {
        let write_txn = self.redb.begin_write()?;
        {
            let mut drafts = write_txn.open_table(DRAFTS_TABLE)?;
            let bytes = postcard::to_allocvec(draft)?;
            drafts.insert(draft.id, bytes.as_slice())?;
        }
        write_txn.commit()?;

        self.append_audit(AuditEvent {
            timestamp_ms: now_ms(),
            draft_id: draft.id,
            kind: draft.kind.clone(),
            outcome: format!("RETRY #{} ({err_msg})", draft.attempts),
            zoho_entity_id: None,
        })?;
        Ok(())
    }

    fn move_to_dlq(&self, draft: &OfflineDraft, reason: &str) -> Result<(), anyhow::Error> {
        let write_txn = self.redb.begin_write()?;
        {
            let mut drafts = write_txn.open_table(DRAFTS_TABLE)?;
            let mut dlq = write_txn.open_table(DLQ_TABLE)?;
            drafts.remove(draft.id)?;
            let bytes = postcard::to_allocvec(draft)?;
            dlq.insert(draft.id, bytes.as_slice())?;
        }
        write_txn.commit()?;

        self.append_audit(AuditEvent {
            timestamp_ms: now_ms(),
            draft_id: draft.id,
            kind: draft.kind.clone(),
            outcome: format!("DLQ_REJECTED ({reason})"),
            zoho_entity_id: None,
        })?;
        Ok(())
    }

    fn append_audit(&self, event: AuditEvent) -> Result<(), anyhow::Error> {
        // Big-endian timestamp + draft_id preserves chronological order in fjall's LSM keyspace
        let mut key = Vec::with_capacity(24);
        key.extend_from_slice(&event.timestamp_ms.to_be_bytes());
        key.extend_from_slice(&event.draft_id.to_be_bytes());
        let val = postcard::to_allocvec(&event)?;
        self.audit_partition.insert(key, val)?;
        self.keyspace.persist(fjall::PersistMode::SyncAll)?;
        Ok(())
    }
}

enum SyncOutcome {
    Transient(String),
    Permanent(String),
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
