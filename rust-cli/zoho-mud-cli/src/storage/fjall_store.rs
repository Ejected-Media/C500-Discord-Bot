use crate::storage::{chrono_key, now_ms};
use anyhow::Result;
use fjall::{Keyspace, PartitionHandle, PersistMode};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum LogKind {
    DraftQueued,
    DraftSynced,
    SyncRetry,
    SyncRejected,
    LevelUp,
    AuthRefreshed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub timestamp_ms: u128,
    pub seq_id: u64,
    pub kind: LogKind,
    pub detail: String,
    pub zoho_entity_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub timestamp_ms: u128,
    pub seq_id: u64,
    pub room: String,
    pub line: String,
}

pub struct FjallStore {
    pub keyspace: Keyspace,
    pub audit_log: PartitionHandle,
    pub mud_transcript: PartitionHandle,
}

impl FjallStore {
    pub fn new(
        keyspace: Keyspace,
        audit_log: PartitionHandle,
        mud_transcript: PartitionHandle,
    ) -> Self {
        Self {
            keyspace,
            audit_log,
            mud_transcript,
        }
    }

    pub fn append_audit(
        &self,
        seq_id: u64,
        kind: LogKind,
        detail: impl Into<String>,
        zoho_entity_id: Option<String>,
        sync_now: bool,
    ) -> Result<()> {
        let ts = now_ms();
        let entry = AuditEvent {
            timestamp_ms: ts,
            seq_id,
            kind,
            detail: detail.into(),
            zoho_entity_id,
        };
        let key = chrono_key(ts, seq_id);
        let val = postcard::to_allocvec(&entry)?;
        self.audit_log.insert(key, val)?;
        if sync_now {
            self.keyspace.persist(PersistMode::SyncAll)?;
        }
        Ok(())
    }

    pub fn append_transcript(
        &self,
        seq_id: u64,
        room: impl Into<String>,
        line: impl Into<String>,
    ) -> Result<()> {
        let ts = now_ms();
        let entry = TranscriptEntry {
            timestamp_ms: ts,
            seq_id,
            room: room.into(),
            line: line.into(),
        };
        let key = chrono_key(ts, seq_id);
        let val = postcard::to_allocvec(&entry)?;
        self.mud_transcript.insert(key, val)?;
        Ok(())
    }

    /// Returns the most recent `limit` audit events in chronological order.
    pub fn recent_audit_events(&self, limit: usize) -> Result<Vec<AuditEvent>> {
        let mut all = Vec::new();
        for item in self.audit_log.iter() {
            let (_k, v) = item?;
            let ev: AuditEvent = postcard::from_bytes(&v)?;
            all.push(ev);
        }
        if all.len() > limit {
            all.drain(0..all.len() - limit);
        }
        Ok(all)
    }

    /// Returns the most recent `limit` MUD transcript lines in chronological order.
    pub fn recent_transcript(&self, limit: usize) -> Result<Vec<TranscriptEntry>> {
        let mut all = Vec::new();
        for item in self.mud_transcript.iter() {
            let (_k, v) = item?;
            let entry: TranscriptEntry = postcard::from_bytes(&v)?;
            all.push(entry);
        }
        if all.len() > limit {
            all.drain(0..all.len() - limit);
        }
        Ok(all)
    }
}
