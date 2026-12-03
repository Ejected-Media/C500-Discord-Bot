pub mod fjall_store;
pub mod redb_store;

use anyhow::Result;
use fjall::{Config as FjallConfig, Keyspace, PartitionCreateOptions, PartitionHandle};
use redb::Database;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub use fjall_store::{AuditEvent, FjallStore, LogKind, TranscriptEntry};
pub use redb_store::{
    BackoffState, DraftKind, DraftStatus, OfflineDraft, PlayerProgress, RedbStore, ZohoOAuthRecord,
};

pub struct StorageEngine {
    pub redb: RedbStore,
    pub fjall: FjallStore,
}

impl StorageEngine {
    pub fn open(base_dir: impl AsRef<Path>) -> Result<Self> {
        let base = base_dir.as_ref();
        std::fs::create_dir_all(base)?;

        let redb_path = base.join("mud_state.redb");
        let db = Arc::new(Database::create(redb_path)?);
        let redb = RedbStore::new(db)?;

        let fjall_path = base.join("mud_logs.fjall");
        let keyspace: Keyspace = FjallConfig::new(fjall_path).open()?;
        let audit_log: PartitionHandle =
            keyspace.open_partition("audit_log", PartitionCreateOptions::default())?;
        let mud_transcript: PartitionHandle =
            keyspace.open_partition("mud_transcript", PartitionCreateOptions::default())?;

        let fjall = FjallStore::new(keyspace, audit_log, mud_transcript);

        Ok(Self { redb, fjall })
    }
}

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// 24-byte big-endian composite key (`timestamp_ms` + `seq_id`) for chronological LSM scans.
pub fn chrono_key(timestamp_ms: u128, seq_id: u64) -> [u8; 24] {
    let mut key = [0u8; 24];
    key[..16].copy_from_slice(&timestamp_ms.to_be_bytes());
    key[16..].copy_from_slice(&seq_id.to_be_bytes());
    key
}
