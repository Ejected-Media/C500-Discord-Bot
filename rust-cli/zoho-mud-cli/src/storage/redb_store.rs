use anyhow::{anyhow, Result};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const DRAFTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("offline_drafts");
pub const DLQ_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("dlq_drafts");
pub const PLAYER_STATE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("player_state");
pub const AUTH_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("zoho_auth");
pub const CUSTOMER_CACHE_TABLE: TableDefinition<&str, &str> = TableDefinition::new("customer_cache");
pub const ACCOUNT_CACHE_TABLE: TableDefinition<&str, &str> = TableDefinition::new("account_cache");

const KEY_PLAYER_PROGRESS: &str = "progress";
const KEY_SYNC_BACKOFF: &str = "sync_backoff";
const KEY_ZOHO_OAUTH: &str = "zoho_books_oauth";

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
pub struct PlayerProgress {
    pub room: String,
    pub xp: u64,
    pub level: u32,
    pub next_draft_id: u64,
}

impl Default for PlayerProgress {
    fn default() -> Self {
        Self {
            room: "Invoice Citadel".to_string(),
            xp: 0,
            level: 1,
            next_draft_id: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BackoffState {
    pub consecutive_failures: u32,
    pub next_allowed_at_ms: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZohoOAuthRecord {
    pub accounts_url: String,
    pub api_domain: String,
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub access_token: Option<String>,
    pub expires_at_ms: u128,
}

pub struct RedbStore {
    pub db: Arc<Database>,
}

impl RedbStore {
    pub fn new(db: Arc<Database>) -> Result<Self> {
        let txn = db.begin_write()?;
        {
            let _ = txn.open_table(DRAFTS_TABLE)?;
            let _ = txn.open_table(DLQ_TABLE)?;
            let mut player_tbl = txn.open_table(PLAYER_STATE_TABLE)?;
            if player_tbl.get(KEY_PLAYER_PROGRESS)?.is_none() {
                let bytes = postcard::to_allocvec(&PlayerProgress::default())?;
                player_tbl.insert(KEY_PLAYER_PROGRESS, bytes.as_slice())?;
            }
            let _ = txn.open_table(AUTH_TABLE)?;
            let _ = txn.open_table(CUSTOMER_CACHE_TABLE)?;
            let _ = txn.open_table(ACCOUNT_CACHE_TABLE)?;
        }
        txn.commit()?;
        Ok(Self { db })
    }

    pub fn get_progress(&self) -> Result<PlayerProgress> {
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(PLAYER_STATE_TABLE)?;
        match tbl.get(KEY_PLAYER_PROGRESS)? {
            Some(v) => Ok(postcard::from_bytes(v.value())?),
            None => Ok(PlayerProgress::default()),
        }
    }

    pub fn save_progress(&self, progress: &PlayerProgress) -> Result<()> {
        let bytes = postcard::to_allocvec(progress)?;
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(PLAYER_STATE_TABLE)?;
            tbl.insert(KEY_PLAYER_PROGRESS, bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Enqueues a draft and atomically increments `PlayerProgress::next_draft_id`.
    pub fn enqueue_draft(
        &self,
        kind: DraftKind,
        organization_id: String,
        payload_json: String,
        xp_reward: u64,
    ) -> Result<OfflineDraft> {
        let txn = self.db.begin_write()?;
        let draft = {
            let mut player_tbl = txn.open_table(PLAYER_STATE_TABLE)?;
            let mut drafts_tbl = txn.open_table(DRAFTS_TABLE)?;

            let mut progress: PlayerProgress = player_tbl
                .get(KEY_PLAYER_PROGRESS)?
                .map(|v| postcard::from_bytes(v.value()))
                .transpose()?
                .unwrap_or_default();

            let id = progress.next_draft_id;
            progress.next_draft_id = progress.next_draft_id.saturating_add(1);

            let draft = OfflineDraft {
                id,
                kind,
                organization_id,
                payload_json,
                status: DraftStatus::Pending,
                attempts: 0,
                xp_reward,
            };

            let draft_bytes = postcard::to_allocvec(&draft)?;
            let prog_bytes = postcard::to_allocvec(&progress)?;

            drafts_tbl.insert(id, draft_bytes.as_slice())?;
            player_tbl.insert(KEY_PLAYER_PROGRESS, prog_bytes.as_slice())?;
            draft
        };
        txn.commit()?;
        Ok(draft)
    }

    /// Claims up to `batch_limit` `Pending` or lease-expired `InFlight` drafts.
    pub fn claim_drafts(&self, batch_limit: usize, now: u128, lease_ms: u128) -> Result<Vec<OfflineDraft>> {
        let txn = self.db.begin_write()?;
        let mut claimed = Vec::new();
        {
            let mut drafts_tbl = txn.open_table(DRAFTS_TABLE)?;
            let mut updates: Vec<(u64, OfflineDraft)> = Vec::new();

            for item in drafts_tbl.iter()? {
                let (k, v) = item?;
                let mut draft: OfflineDraft = postcard::from_bytes(v.value())?;
                let eligible = match draft.status {
                    DraftStatus::Pending => true,
                    DraftStatus::InFlight { lease_until_ms } => now > lease_until_ms,
                    DraftStatus::Rejected { .. } => false,
                };
                if eligible && updates.len() < batch_limit {
                    draft.status = DraftStatus::InFlight {
                        lease_until_ms: now.saturating_add(lease_ms),
                    };
                    updates.push((k.value(), draft));
                }
            }

            for (id, draft) in updates {
                let bytes = postcard::to_allocvec(&draft)?;
                drafts_tbl.insert(id, bytes.as_slice())?;
                claimed.push(draft);
            }
        }
        txn.commit()?;
        Ok(claimed)
    }

    pub fn complete_draft_and_award_xp(&self, draft_id: u64, xp_gain: u64) -> Result<(u64, u32, bool)> {
        let txn = self.db.begin_write()?;
        let result = {
            let mut drafts_tbl = txn.open_table(DRAFTS_TABLE)?;
            let mut player_tbl = txn.open_table(PLAYER_STATE_TABLE)?;

            drafts_tbl.remove(draft_id)?;

            let mut progress: PlayerProgress = player_tbl
                .get(KEY_PLAYER_PROGRESS)?
                .map(|v| postcard::from_bytes(v.value()))
                .transpose()?
                .unwrap_or_default();

            progress.xp = progress.xp.saturating_add(xp_gain);
            let computed_level = ((progress.xp / 100) as u32) + 1;
            let leveled_up = computed_level > progress.level;
            progress.level = computed_level;

            let bytes = postcard::to_allocvec(&progress)?;
            player_tbl.insert(KEY_PLAYER_PROGRESS, bytes.as_slice())?;

            (progress.xp, progress.level, leveled_up)
        };
        txn.commit()?;
        Ok(result)
    }

    pub fn return_draft_to_pending(&self, draft: &OfflineDraft) -> Result<()> {
        let bytes = postcard::to_allocvec(draft)?;
        let txn = self.db.begin_write()?;
        {
            let mut drafts_tbl = txn.open_table(DRAFTS_TABLE)?;
            drafts_tbl.insert(draft.id, bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn move_draft_to_dlq(&self, draft: &OfflineDraft) -> Result<()> {
        let bytes = postcard::to_allocvec(draft)?;
        let txn = self.db.begin_write()?;
        {
            let mut drafts_tbl = txn.open_table(DRAFTS_TABLE)?;
            let mut dlq_tbl = txn.open_table(DLQ_TABLE)?;
            drafts_tbl.remove(draft.id)?;
            dlq_tbl.insert(draft.id, bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn queue_counts(&self) -> Result<(u64, u64)> {
        let txn = self.db.begin_read()?;
        let drafts_tbl = txn.open_table(DRAFTS_TABLE)?;
        let dlq_tbl = txn.open_table(DLQ_TABLE)?;
        Ok((drafts_tbl.len()?, dlq_tbl.len()?))
    }

    pub fn get_oauth(&self) -> Result<ZohoOAuthRecord> {
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(AUTH_TABLE)?;
        let raw = tbl
            .get(KEY_ZOHO_OAUTH)?
            .ok_or_else(|| anyhow!("missing zoho_books_oauth in redb"))?;
        Ok(postcard::from_bytes(raw.value())?)
    }

    pub fn save_oauth(&self, record: &ZohoOAuthRecord) -> Result<()> {
        let bytes = postcard::to_allocvec(record)?;
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(AUTH_TABLE)?;
            tbl.insert(KEY_ZOHO_OAUTH, bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_backoff(&self) -> Result<BackoffState> {
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(PLAYER_STATE_TABLE)?;
        match tbl.get(KEY_SYNC_BACKOFF)? {
            Some(v) => Ok(postcard::from_bytes(v.value())?),
            None => Ok(BackoffState::default()),
        }
    }

    pub fn save_backoff(&self, backoff: &BackoffState) -> Result<()> {
        let bytes = postcard::to_allocvec(backoff)?;
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(PLAYER_STATE_TABLE)?;
            tbl.insert(KEY_SYNC_BACKOFF, bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn cache_customer(&self, alias_or_name: &str, zoho_customer_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(CUSTOMER_CACHE_TABLE)?;
            tbl.insert(alias_or_name, zoho_customer_id)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn lookup_customer(&self, alias_or_name: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(CUSTOMER_CACHE_TABLE)?;
        Ok(tbl.get(alias_or_name)?.map(|v| v.value().to_string()))
    }

    pub fn cache_account(&self, alias_or_name: &str, zoho_account_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(ACCOUNT_CACHE_TABLE)?;
            tbl.insert(alias_or_name, zoho_account_id)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn lookup_account(&self, alias_or_name: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(ACCOUNT_CACHE_TABLE)?;
        Ok(tbl.get(alias_or_name)?.map(|v| v.value().to_string()))
    }
}
