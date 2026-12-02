use fjall::PartitionHandle;
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

// redb tables
pub const DRAFTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("offline_drafts");
pub const DLQ_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("dlq_drafts");
pub const PLAYER_STATE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("player_state");
pub const CUSTOMER_CACHE_TABLE: TableDefinition<&str, &str> = TableDefinition::new("customer_cache");
pub const ACCOUNT_CACHE_TABLE: TableDefinition<&str, &str> = TableDefinition::new("account_cache");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DraftKind {
    ForgeInvoice,
    TitheExpense,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlayerProgress {
    pub room: String,
    pub xp: u64,
    pub level: u32,
    pub next_draft_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LogRecord {
    DraftQueued { draft_id: u64, kind: DraftKind, summary: String },
    RoomObserved { room: String, target: Option<String> },
    DraftSynced { draft_id: u64, zoho_id: String, xp_gained: u64 },
    SyncRejected { draft_id: u64, reason: String },
    LevelUp { new_level: u32, total_xp: u64 },
    TranscriptLine { line: String },
}

pub struct StorageEngine {
    pub redb: Arc<Database>,
    pub audit_log: PartitionHandle,
    pub mud_transcript: PartitionHandle,
    pub org_id: String,
}

impl StorageEngine {
    pub fn handle_forge(
        &self,
        customer_key: &str,
        amount_cents: u64,
        item_desc: &str,
    ) -> Result<String, anyhow::Error> {
        let write_txn = self.redb.begin_write()?;
        let (draft_id, zoho_customer_id, xp) = {
            let mut player_tbl = write_txn.open_table(PLAYER_STATE_TABLE)?;
            let mut drafts_tbl = write_txn.open_table(DRAFTS_TABLE)?;
            let cust_tbl = write_txn.open_table(CUSTOMER_CACHE_TABLE)?;

            // Read cached customer_id (fallback to raw key if offline before cache warm)
            let customer_id = cust_tbl
                .get(customer_key)?
                .map(|v| v.value().to_string())
                .unwrap_or_else(|| format!("uncached:{customer_key}"));

            let mut state: PlayerProgress = player_tbl
                .get("progress")?
                .map(|v| postcard::from_bytes(v.value()))
                .transpose()?
                .unwrap_or_else(|| PlayerProgress {
                    room: "Invoice Citadel".to_string(),
                    xp: 0,
                    level: 1,
                    next_draft_id: 1,
                });

            let id = state.next_draft_id;
            state.next_draft_id += 1;
            let xp_reward = 25;

            let payload_json = serde_json::json!({
                "customer_id": customer_id,
                "line_items": [{
                    "name": item_desc,
                    "rate": (amount_cents as f64) / 100.0,
                    "quantity": 1
                }],
                "status": "draft"
            })
            .to_string();

            let draft = OfflineDraft {
                id,
                kind: DraftKind::ForgeInvoice,
                organization_id: self.org_id.clone(),
                payload_json,
                status: DraftStatus::Pending,
                attempts: 0,
                xp_reward,
            };

            drafts_tbl.insert(id, postcard::to_allocvec(&draft)?.as_slice())?;
            player_tbl.insert("progress", postcard::to_allocvec(&state)?.as_slice())?;
            (id, customer_id, xp_reward)
        };
        write_txn.commit()?;

        self.append_log(&self.audit_log, draft_id, &LogRecord::DraftQueued {
            draft_id,
            kind: DraftKind::ForgeInvoice,
            summary: format!("customer={zoho_customer_id} cents={amount_cents} item={item_desc}"),
        })?;
        self.append_log(&self.mud_transcript, draft_id, &LogRecord::TranscriptLine {
            line: format!("[FORGE] Draft #{draft_id} forged for {customer_key} (+{xp} XP on sync)"),
        })?;

        Ok(format!("Forged invoice draft #{draft_id} in redb (queued for Zoho Books sync)."))
    }

    pub fn handle_tithe(
        &self,
        account_alias: &str,
        amount_cents: u64,
        note: &str,
    ) -> Result<String, anyhow::Error> {
        let write_txn = self.redb.begin_write()?;
        let (draft_id, account_id) = {
            let mut player_tbl = write_txn.open_table(PLAYER_STATE_TABLE)?;
            let mut drafts_tbl = write_txn.open_table(DRAFTS_TABLE)?;
            let acct_tbl = write_txn.open_table(ACCOUNT_CACHE_TABLE)?;

            let acct_id = acct_tbl
                .get(account_alias)?
                .map(|v| v.value().to_string())
                .unwrap_or_else(|| format!("uncached:{account_alias}"));

            let mut state: PlayerProgress = player_tbl
                .get("progress")?
                .map(|v| postcard::from_bytes(v.value()))
                .transpose()?
                .unwrap_or_else(|| PlayerProgress {
                    room: "Expense Vault".to_string(),
                    xp: 0,
                    level: 1,
                    next_draft_id: 1,
                });

            let id = state.next_draft_id;
            state.next_draft_id += 1;

            let payload_json = serde_json::json!({
                "account_id": acct_id,
                "amount": (amount_cents as f64) / 100.0,
                "description": note
            })
            .to_string();

            let draft = OfflineDraft {
                id,
                kind: DraftKind::TitheExpense,
                organization_id: self.org_id.clone(),
                payload_json,
                status: DraftStatus::Pending,
                attempts: 0,
                xp_reward: 20,
            };

            drafts_tbl.insert(id, postcard::to_allocvec(&draft)?.as_slice())?;
            player_tbl.insert("progress", postcard::to_allocvec(&state)?.as_slice())?;
            (id, acct_id)
        };
        write_txn.commit()?;

        self.append_log(&self.audit_log, draft_id, &LogRecord::DraftQueued {
            draft_id,
            kind: DraftKind::TitheExpense,
            summary: format!("account={account_id} cents={amount_cents} note={note}"),
        })?;
        self.append_log(&self.mud_transcript, draft_id, &LogRecord::TranscriptLine {
            line: format!("[TITHE] Expense draft #{draft_id} offered to {account_alias}"),
        })?;

        Ok(format!("Recorded tithe expense draft #{draft_id} in redb."))
    }

    pub fn handle_look(&self, target: Option<&str>) -> Result<String, anyhow::Error> {
        let read_txn = self.redb.begin_read()?;
        let (state, pending_count, dlq_count, target_info) = {
            let player_tbl = read_txn.open_table(PLAYER_STATE_TABLE)?;
            let drafts_tbl = read_txn.open_table(DRAFTS_TABLE)?;
            let dlq_tbl = read_txn.open_table(DLQ_TABLE)?;
            let cust_tbl = read_txn.open_table(CUSTOMER_CACHE_TABLE)?;
            let acct_tbl = read_txn.open_table(ACCOUNT_CACHE_TABLE)?;

            let state: PlayerProgress = player_tbl
                .get("progress")?
                .map(|v| postcard::from_bytes(v.value()))
                .transpose()?
                .unwrap_or_else(|| PlayerProgress {
                    room: "Invoice Citadel".to_string(),
                    xp: 0,
                    level: 1,
                    next_draft_id: 1,
                });

            let pending = drafts_tbl.len()?;
            let dlq = dlq_tbl.len()?;

            let inspected = if let Some(t) = target {
                if let Some(cid) = cust_tbl.get(t)? {
                    format!(" | Cached Customer '{t}' -> {}", cid.value())
                } else if let Some(aid) = acct_tbl.get(t)? {
                    format!(" | Cached Account '{t}' -> {}", aid.value())
                } else {
                    format!(" | Target '{t}' not in local redb cache")
                }
            } else {
                String::new()
            };

            (state, pending, dlq, inspected)
        };

        // Append observation to mud_transcript only (not audit_log)
        self.append_log(&self.mud_transcript, state.next_draft_id, &LogRecord::RoomObserved {
            room: state.room.clone(),
            target: target.map(str::to_string),
        })?;

        Ok(format!(
            "Room: {} | Lv.{} ({} XP) | Queue: {} pending, {} DLQ{}",
            state.room, state.level, state.xp, pending_count, dlq_count, target_info
        ))
    }

    pub fn award_xp_on_sync(
        &self,
        draft_id: u64,
        zoho_id: &str,
        xp_gain: u64,
    ) -> Result<(), anyhow::Error> {
        let write_txn = self.redb.begin_write()?;
        let leveled_up_to = {
            let mut player_tbl = write_txn.open_table(PLAYER_STATE_TABLE)?;
            let mut state: PlayerProgress = player_tbl
                .get("progress")?
                .map(|v| postcard::from_bytes(v.value()))
                .transpose()?
                .unwrap_or_else(|| PlayerProgress {
                    room: "Invoice Citadel".to_string(),
                    xp: 0,
                    level: 1,
                    next_draft_id: 1,
                });

            state.xp += xp_gain;
            let new_level = ((state.xp / 100) as u32) + 1;
            let leveled = if new_level > state.level {
                state.level = new_level;
                Some(new_level)
            } else {
                None
            };

            player_tbl.insert("progress", postcard::to_allocvec(&state)?.as_slice())?;
            leveled
        };
        write_txn.commit()?;

        self.append_log(&self.audit_log, draft_id, &LogRecord::DraftSynced {
            draft_id,
            zoho_id: zoho_id.to_string(),
            xp_gained: xp_gain,
        })?;

        if let Some(lvl) = leveled_up_to {
            self.append_log(&self.audit_log, draft_id, &LogRecord::LevelUp {
                new_level: lvl,
                total_xp: lvl as u64 * 100,
            })?;
        }
        Ok(())
    }

    fn append_log(
        &self,
        partition: &PartitionHandle,
        seq_id: u64,
        record: &LogRecord,
    ) -> Result<(), anyhow::Error> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let mut key = Vec::with_capacity(24);
        key.extend_from_slice(&ts.to_be_bytes());
        key.extend_from_slice(&seq_id.to_be_bytes());
        let val = postcard::to_allocvec(record)?;
        partition.insert(key, val)?;
        Ok(())
    }
}
