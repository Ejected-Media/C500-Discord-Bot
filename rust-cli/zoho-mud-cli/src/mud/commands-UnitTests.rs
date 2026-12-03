#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{DraftStatus, LogKind, StorageEngine};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct MockSyncTrigger {
        drain_result: Result<usize, String>,
        warm_result: Result<(usize, usize), String>,
        drain_calls: AtomicUsize,
        warm_calls: AtomicUsize,
    }

    impl MockSyncTrigger {
        fn succeeding(synced: usize, customers: usize, accounts: usize) -> Self {
            Self {
                drain_result: Ok(synced),
                warm_result: Ok((customers, accounts)),
                drain_calls: AtomicUsize::new(0),
                warm_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl SyncTrigger for MockSyncTrigger {
        async fn drain_now(&self, _batch_limit: usize) -> Result<usize> {
            self.drain_calls.fetch_add(1, Ordering::SeqCst);
            match &self.drain_result {
                Ok(n) => Ok(*n),
                Err(msg) => Err(anyhow!("{msg}")),
            }
        }

        async fn warm_caches(&self) -> Result<(usize, usize)> {
            self.warm_calls.fetch_add(1, Ordering::SeqCst);
            match &self.warm_result {
                Ok(pair) => Ok(*pair),
                Err(msg) => Err(anyhow!("{msg}")),
            }
        }
    }

    fn temp_storage(label: &str) -> (Arc<StorageEngine>, std::path::PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("zoho_mud_test_{label}_{nanos}"));
        let engine = Arc::new(StorageEngine::open(&dir).expect("open temporary StorageEngine"));
        (engine, dir)
    }

    #[test]
    fn test_redb_customer_and_account_caching() {
        let (storage, dir) = temp_storage("cache");

        storage
            .redb
            .cache_customer("acme_corp", "cust_9001")
            .expect("cache customer");
        storage
            .redb
            .cache_account("cloud_hosting", "acct_4002")
            .expect("cache account");

        assert_eq!(
            storage.redb.lookup_customer("acme_corp").unwrap(),
            Some("cust_9001".to_string())
        );
        assert_eq!(
            storage.redb.lookup_customer("missing_client").unwrap(),
            None
        );
        assert_eq!(
            storage.redb.lookup_account("cloud_hosting").unwrap(),
            Some("acct_4002".to_string())
        );
        assert_eq!(
            storage.redb.lookup_account("missing_acct").unwrap(),
            None
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_redb_draft_queuing_and_claiming() {
        let (storage, dir) = temp_storage("queue");

        let d1 = storage
            .redb
            .enqueue_draft(
                DraftKind::ForgeInvoice,
                "org_test".to_string(),
                r#"{"customer_id":"cust_1"}"#.to_string(),
                25,
            )
            .expect("enqueue first draft");
        let d2 = storage
            .redb
            .enqueue_draft(
                DraftKind::TitheExpense,
                "org_test".to_string(),
                r#"{"account_id":"acct_1"}"#.to_string(),
                20,
            )
            .expect("enqueue second draft");

        assert_eq!(d1.id, 1);
        assert_eq!(d2.id, 2);
        assert_eq!(storage.redb.queue_counts().unwrap(), (2, 0));

        let claimed = storage
            .redb
            .claim_drafts(1, 1_000_000, 30_000)
            .expect("claim 1 draft");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, 1);
        assert!(matches!(
            claimed[0].status,
            DraftStatus::InFlight {
                lease_until_ms: 1_030_000
            }
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn test_command_handler_forge_tithe_look_go_and_sync() {
        let (storage, dir) = temp_storage("commands");
        storage
            .redb
            .cache_customer("acme_corp", "cust_777")
            .unwrap();
        storage
            .redb
            .cache_account("cloud_hosting", "acct_888")
            .unwrap();

        let sync_mock = Arc::new(MockSyncTrigger::succeeding(2, 5, 8));
        let trigger: Arc<dyn SyncTrigger> = sync_mock.clone();
        let handler = CommandHandler::new(storage.clone(), trigger, "org_test");

        let forge_out = handler
            .execute(r#"forge acme_corp 150.00 "Sprint Milestone""#)
            .await
            .unwrap();
        assert!(forge_out.contains("FORGE #1"));
        assert!(forge_out.contains("150.00"));

        let tithe_out = handler
            .execute("tithe cloud_hosting 45.25 Server Node")
            .await
            .unwrap();
        assert!(tithe_out.contains("TITHE #2"));
        assert!(tithe_out.contains("45.25"));

        assert_eq!(storage.redb.queue_counts().unwrap(), (2, 0));

        let look_out = handler.execute("look acme_corp").await.unwrap();
        assert!(look_out.contains("Invoice Citadel"));
        assert!(look_out.contains("2 pending"));
        assert!(look_out.contains("cust_777"));

        let go_out = handler.execute("go vault").await.unwrap();
        assert!(go_out.contains("Expense Vault"));
        assert_eq!(storage.redb.get_progress().unwrap().room, "Expense Vault");

        // Simulate worker settling both queued drafts and awarding XP
        storage.redb.complete_draft_and_award_xp(1, 25).unwrap();
        storage.redb.complete_draft_and_award_xp(2, 20).unwrap();
        storage
            .fjall
            .append_audit(1, LogKind::DraftSynced, "Synced draft #1", Some("inv_1".into()), false)
            .unwrap();

        let sync_out = handler.execute("sync").await.unwrap();
        assert_eq!(sync_mock.drain_calls.load(Ordering::SeqCst), 1);
        assert!(sync_out.contains("45 XP"));

        let audit_out = handler.execute("audit 10").await.unwrap();
        assert!(audit_out.contains("DraftQueued"));
        assert!(audit_out.contains("DraftSynced"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn test_command_handler_rejects_bad_amount_and_missing_args() {
        let (storage, dir) = temp_storage("errors");
        let sync_mock = Arc::new(MockSyncTrigger::succeeding(0, 0, 0));
        let handler = CommandHandler::new(storage.clone(), sync_mock, "org_test");

        let bad_amount = handler.execute("forge acme not_a_number Widget").await;
        assert!(bad_amount.is_err());

        let missing_args = handler.execute("tithe only_one_arg").await;
        assert!(missing_args.is_err());

        let _ = std::fs::remove_dir_all(dir);
    }
}
