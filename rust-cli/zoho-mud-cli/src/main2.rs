mod mud;
mod storage;
mod zoho;

use crate::mud::{CommandHandler, MudTui, SyncTrigger};
use crate::storage::{
    now_ms, BackoffState, DraftKind, DraftStatus, LogKind, OfflineDraft, StorageEngine,
    ZohoOAuthRecord,
};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use clap::Parser;
use rand::Rng;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::time::sleep;

const LEASE_MS: u128 = 30_000;

#[derive(Parser, Debug)]
#[command(
    name = "zoho-mud-cli",
    version,
    about = "Offline-first Rust CLI MUD accounting game with Zoho Books, redb, and fjall"
)]
struct CliArgs {
    /// Directory for redb and fjall data files
    #[arg(long, default_value = "./zoho_mud_data")]
    data_dir: PathBuf,

    /// Zoho Books Organization ID (or set ZOHO_ORG_ID)
    #[arg(long, env = "ZOHO_ORG_ID", default_value = "org_demo")]
    org_id: String,

    /// Background sync poll interval in seconds
    #[arg(long, default_value_t = 20)]
    sync_interval_secs: u64,

    /// Run a line-oriented stdin/stdout MUD loop instead of the ratatui TUI
    #[arg(long)]
    plain_cli: bool,

    /// Optional: seed Zoho OAuth record into redb before starting
    #[arg(long)]
    seed_oauth: bool,

    #[arg(long, env = "ZOHO_ACCOUNTS_URL", default_value = "https://accounts.zoho.com")]
    accounts_url: String,

    #[arg(long, env = "ZOHO_API_DOMAIN", default_value = "https://www.zohoapis.com")]
    api_domain: String,

    #[arg(long, env = "ZOHO_CLIENT_ID")]
    client_id: Option<String>,

    #[arg(long, env = "ZOHO_CLIENT_SECRET")]
    client_secret: Option<String>,

    #[arg(long, env = "ZOHO_REFRESH_TOKEN")]
    refresh_token: Option<String>,
}

pub struct SyncWorker {
    pub storage: Arc<StorageEngine>,
    pub http: reqwest::Client,
    pub org_id: String,
    pub drain_lock: Arc<Mutex<()>>,
    pub refresh_lock: Arc<Mutex<()>>,
}

impl SyncWorker {
    pub fn new(storage: Arc<StorageEngine>, org_id: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            storage,
            http,
            org_id: org_id.into(),
            drain_lock: Arc::new(Mutex::new(())),
            refresh_lock: Arc::new(Mutex::new(())),
        })
    }

    pub async fn run_background(self: Arc<Self>, interval: Duration) {
        loop {
            sleep(interval).await;
            let _ = self.drain_once(10).await;
        }
    }

    pub async fn drain_once(&self, batch_limit: usize) -> Result<usize> {
        let _guard = self.drain_lock.lock().await;

        let now = now_ms();
        let backoff = self.storage.redb.get_backoff()?;
        if backoff.next_allowed_at_ms > now {
            return Ok(0);
        }

        let claimed = self.storage.redb.claim_drafts(batch_limit, now, LEASE_MS)?;
        if claimed.is_empty() {
            return Ok(0);
        }

        let mut synced_count = 0;
        let mut hit_transient_error = false;

        for mut draft in claimed {
            match self.dispatch_draft(&draft).await {
                Ok(zoho_id) => {
                    let (_xp, level, leveled_up) = self
                        .storage
                        .redb
                        .complete_draft_and_award_xp(draft.id, draft.xp_reward)?;

                    self.storage.fjall.append_audit(
                        draft.id,
                        LogKind::DraftSynced,
                        format!("Synced {:?} (+{} XP)", draft.kind, draft.xp_reward),
                        Some(zoho_id),
                        true,
                    )?;

                    if leveled_up {
                        self.storage.fjall.append_audit(
                            draft.id,
                            LogKind::LevelUp,
                            format!("Reached adventure level {level}"),
                            None,
                            true,
                        )?;
                    }

                    synced_count += 1;
                }
                Err(DispatchError::Transient(reason)) => {
                    hit_transient_error = true;
                    draft.attempts = draft.attempts.saturating_add(1);
                    draft.status = DraftStatus::Pending;
                    self.storage.redb.return_draft_to_pending(&draft)?;

                    self.storage.fjall.append_audit(
                        draft.id,
                        LogKind::SyncRetry,
                        format!("Attempt #{} transient failure: {reason}", draft.attempts),
                        None,
                        false,
                    )?;
                }
                Err(DispatchError::Permanent(reason)) => {
                    draft.attempts = draft.attempts.saturating_add(1);
                    draft.status = DraftStatus::Rejected {
                        reason: reason.clone(),
                    };
                    self.storage.redb.move_draft_to_dlq(&draft)?;

                    self.storage.fjall.append_audit(
                        draft.id,
                        LogKind::SyncRejected,
                        format!("Moved to DLQ: {reason}"),
                        None,
                        true,
                    )?;
                }
            }
        }

        if hit_transient_error {
            self.apply_backoff()?;
        } else if synced_count > 0 {
            self.storage.redb.save_backoff(&BackoffState::default())?;
        }

        Ok(synced_count)
    }

    async fn dispatch_draft(
        &self,
        draft: &OfflineDraft,
    ) -> std::result::Result<String, DispatchError> {
        let (token, api_domain) = self
            .get_access_token(false)
            .await
            .map_err(|e| DispatchError::Transient(format!("OAuth error: {e}")))?;

        match self.send_draft_request(draft, &token, &api_domain).await {
            Ok(SendResult::Created(id)) => Ok(id),
            Ok(SendResult::Unauthorized) => {
                let (refreshed_token, refreshed_domain) = self
                    .get_access_token(true)
                    .await
                    .map_err(|e| DispatchError::Transient(format!("OAuth refresh on 401 failed: {e}")))?;
                match self
                    .send_draft_request(draft, &refreshed_token, &refreshed_domain)
                    .await
                {
                    Ok(SendResult::Created(id)) => Ok(id),
                    Ok(SendResult::Unauthorized) => Err(DispatchError::Permanent(
                        "HTTP 401 after token refresh".to_string(),
                    )),
                    Ok(SendResult::RateLimitedOrServer(msg)) => Err(DispatchError::Transient(msg)),
                    Ok(SendResult::ClientRejected(msg)) => Err(DispatchError::Permanent(msg)),
                    Err(e) => Err(DispatchError::Transient(e.to_string())),
                }
            }
            Ok(SendResult::RateLimitedOrServer(msg)) => Err(DispatchError::Transient(msg)),
            Ok(SendResult::ClientRejected(msg)) => Err(DispatchError::Permanent(msg)),
            Err(e) => Err(DispatchError::Transient(e.to_string())),
        }
    }

    async fn send_draft_request(
        &self,
        draft: &OfflineDraft,
        access_token: &str,
        api_domain: &str,
    ) -> Result<SendResult> {
        let resource = match draft.kind {
            DraftKind::ForgeInvoice => "invoices",
            DraftKind::TitheExpense => "expenses",
        };
        let url = format!(
            "{}/books/v4/{}?organization_id={}",
            api_domain.trim_end_matches('/'),
            resource,
            draft.organization_id
        );

        let resp = self
            .http
            .post(&url)
            .bearer_auth(access_token)
            .header("Content-Type", "application/json")
            .body(draft.payload_json.clone())
            .send()
            .await?;

        let status = resp.status();
        if status.is_success() {
            let body: serde_json::Value = resp.json().await.unwrap_or_else(|_| serde_json::json!({}));
            let entity_id = body
                .pointer("/invoice/invoice_id")
                .or_else(|| body.pointer("/expense/expense_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("zoho_synced")
                .to_string();
            Ok(SendResult::Created(entity_id))
        } else if status.as_u16() == 401 {
            Ok(SendResult::Unauthorized)
        } else if status.as_u16() == 429 || status.is_server_error() {
            Ok(SendResult::RateLimitedOrServer(format!("HTTP {status}")))
        } else {
            let text = resp.text().await.unwrap_or_default();
            Ok(SendResult::ClientRejected(format!("HTTP {status}: {text}")))
        }
    }

    async fn get_access_token(&self, force_refresh: bool) -> Result<(String, String)> {
        let _guard = self.refresh_lock.lock().await;
        let now = now_ms();
        let mut oauth = self.storage.redb.get_oauth()?;

        let still_valid = !force_refresh
            && oauth.access_token.is_some()
            && now.saturating_add(60_000) < oauth.expires_at_ms;

        if still_valid {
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
            let text = resp.text().await.unwrap_or_default();
            bail!("Zoho token refresh failed ({status}): {text}");
        }

        let payload: serde_json::Value = resp.json().await?;
        let token = payload["access_token"]
            .as_str()
            .context("Zoho OAuth response missing access_token")?
            .to_string();
        let expires_in = payload["expires_in"].as_u64().unwrap_or(3600);

        if let Some(domain) = payload["api_domain"].as_str() {
            if !domain.is_empty() {
                oauth.api_domain = domain.to_string();
            }
        }
        if let Some(rt) = payload["refresh_token"].as_str() {
            if !rt.is_empty() {
                oauth.refresh_token = rt.to_string();
            }
        }

        oauth.access_token = Some(token.clone());
        oauth.expires_at_ms = now.saturating_add((expires_in as u128).saturating_mul(1000));
        self.storage.redb.save_oauth(&oauth)?;

        let _ = self.storage.fjall.append_audit(
            0,
            LogKind::AuthRefreshed,
            format!("Refreshed Zoho access token (expires_in={expires_in}s)"),
            None,
            false,
        );

        Ok((token, oauth.api_domain))
    }

    fn apply_backoff(&self) -> Result<()> {
        let now = now_ms();
        let mut backoff = self.storage.redb.get_backoff()?;
        backoff.consecutive_failures = backoff.consecutive_failures.saturating_add(1);

        let exp_secs = 5u64.saturating_mul(1u64 << backoff.consecutive_failures.min(6));
        let capped_secs = exp_secs.min(300);
        let jitter_ms: u64 = rand::thread_rng().gen_range(0..=1500);
        let delay_ms = (capped_secs * 1000) + jitter_ms;

        backoff.next_allowed_at_ms = now.saturating_add(delay_ms as u128);
        self.storage.redb.save_backoff(&backoff)?;
        Ok(())
    }
}

#[async_trait]
impl SyncTrigger for SyncWorker {
    async fn drain_now(&self, batch_limit: usize) -> Result<usize> {
        self.drain_once(batch_limit).await
    }
}

enum DispatchError {
    Transient(String),
    Permanent(String),
}

enum SendResult {
    Created(String),
    Unauthorized,
    RateLimitedOrServer(String),
    ClientRejected(String),
}

fn maybe_seed_oauth(storage: &StorageEngine, args: &CliArgs) -> Result<()> {
    if !args.seed_oauth {
        return Ok(());
    }
    let client_id = args
        .client_id
        .clone()
        .context("--seed-oauth requires --client-id or ZOHO_CLIENT_ID")?;
    let client_secret = args
        .client_secret
        .clone()
        .context("--seed-oauth requires --client-secret or ZOHO_CLIENT_SECRET")?;
    let refresh_token = args
        .refresh_token
        .clone()
        .context("--seed-oauth requires --refresh-token or ZOHO_REFRESH_TOKEN")?;

    let record = ZohoOAuthRecord {
        accounts_url: args.accounts_url.clone(),
        api_domain: args.api_domain.clone(),
        client_id,
        client_secret,
        refresh_token,
        access_token: None,
        expires_at_ms: 0,
    };
    storage.redb.save_oauth(&record)?;
    Ok(())
}

async fn run_plain_cli(handler: Arc<CommandHandler>) -> Result<()> {
    let mut stdout = io::stdout();
    let mut lines = BufReader::new(io::stdin()).lines();

    stdout
        .write_all(b"Zoho Books MUD CLI ready. Type 'help' or 'quit'.\n")
        .await?;
    loop {
        stdout.write_all(b"cast> ").await?;
        stdout.flush().await?;

        let Some(line) = lines.next_line().await? else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("quit") || trimmed.eq_ignore_ascii_case("exit") {
            break;
        }
        match handler.execute(trimmed).await {
            Ok(out) => {
                stdout.write_all(out.as_bytes()).await?;
                stdout.write_all(b"\n").await?;
            }
            Err(err) => {
                stdout.write_all(format!("Error: {err}\n").as_bytes()).await?;
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = CliArgs::parse();

    let storage = Arc::new(StorageEngine::open(&args.data_dir)?);
    maybe_seed_oauth(&storage, &args)?;

    let worker = Arc::new(SyncWorker::new(Arc::clone(&storage), &args.org_id)?);
    let bg_worker = Arc::clone(&worker);
    let poll_interval = Duration::from_secs(args.sync_interval_secs.max(5));
    tokio::spawn(async move {
        bg_worker.run_background(poll_interval).await;
    });

    let sync_trigger: Arc<dyn SyncTrigger> = worker;
    let handler = Arc::new(CommandHandler::new(
        Arc::clone(&storage),
        sync_trigger,
        &args.org_id,
    ));

    if args.plain_cli {
        run_plain_cli(handler).await
    } else {
        let mut tui = MudTui::new(Arc::clone(&storage), handler);
        tui.run().await
    }
}
