use crate::storage::{DraftKind, LogKind, StorageEngine};
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use std::sync::Arc;

/// Decouples MUD command execution from the Zoho Books HTTP/OAuth worker.
#[async_trait]
pub trait SyncTrigger: Send + Sync {
    async fn drain_now(&self, batch_limit: usize) -> Result<usize>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MudCommand {
    Forge {
        customer: String,
        amount_cents: u64,
        item: String,
    },
    Tithe {
        account: String,
        amount_cents: u64,
        note: String,
    },
    Look {
        target: Option<String>,
    },
    Go {
        zone: String,
    },
    Sync {
        batch_limit: usize,
    },
    Audit {
        limit: usize,
    },
    Help,
}

impl MudCommand {
    /// Parses raw terminal input into a structured MUD command.
    /// Examples:
    /// - `forge acme_corp 125.50 "Website Sprint"`
    /// - `tithe cloud_hosting 42.00 "VPS Renewal"`
    /// - `look` or `look acme_corp`
    /// - `go vault` (citadel | vault | sanctum)
    /// - `sync` or `sync 20`
    /// - `audit` or `audit 10`
    pub fn parse(input: &str) -> Result<Self> {
        let tokens = tokenize_shell_words(input.trim())?;
        let Some((cmd, args)) = tokens.split_first() else {
            return Ok(MudCommand::Look { target: None });
        };

        match cmd.to_ascii_lowercase().as_str() {
            "forge" => {
                if args.len() < 3 {
                    bail!("Usage: forge <customer> <amount> <item_description>");
                }
                let customer = args[0].clone();
                let amount_cents = parse_dollars_to_cents(&args[1])?;
                let item = args[2..].join(" ");
                Ok(MudCommand::Forge {
                    customer,
                    amount_cents,
                    item,
                })
            }
            "tithe" => {
                if args.len() < 3 {
                    bail!("Usage: tithe <account> <amount> <note>");
                }
                let account = args[0].clone();
                let amount_cents = parse_dollars_to_cents(&args[1])?;
                let note = args[2..].join(" ");
                Ok(MudCommand::Tithe {
                    account,
                    amount_cents,
                    note,
                })
            }
            "look" | "l" => Ok(MudCommand::Look {
                target: args.first().cloned(),
            }),
            "go" | "move" => {
                let zone = args
                    .first()
                    .ok_or_else(|| anyhow!("Usage: go <citadel|vault|sanctum>"))?;
                Ok(MudCommand::Go { zone: zone.clone() })
            }
            "sync" => {
                let batch_limit = args
                    .first()
                    .map(|s| s.parse::<usize>())
                    .transpose()
                    .map_err(|_| anyhow!("Invalid batch size for sync"))?
                    .unwrap_or(10);
                Ok(MudCommand::Sync { batch_limit })
            }
            "audit" => {
                let limit = args
                    .first()
                    .map(|s| s.parse::<usize>())
                    .transpose()
                    .map_err(|_| anyhow!("Invalid limit for audit"))?
                    .unwrap_or(8);
                Ok(MudCommand::Audit { limit })
            }
            "help" | "?" => Ok(MudCommand::Help),
            other => bail!("Unknown incantation '{other}'. Type 'help' for commands."),
        }
    }
}

pub struct CommandHandler {
    pub storage: Arc<StorageEngine>,
    pub syncer: Arc<dyn SyncTrigger>,
    pub org_id: String,
}

impl CommandHandler {
    pub fn new(
        storage: Arc<StorageEngine>,
        syncer: Arc<dyn SyncTrigger>,
        org_id: impl Into<String>,
    ) -> Self {
        Self {
            storage,
            syncer,
            org_id: org_id.into(),
        }
    }

    pub async fn execute(&self, raw_input: &str) -> Result<String> {
        let cmd = MudCommand::parse(raw_input)?;
        match cmd {
            MudCommand::Forge {
                customer,
                amount_cents,
                item,
            } => self.exec_forge(&customer, amount_cents, &item),
            MudCommand::Tithe {
                account,
                amount_cents,
                note,
            } => self.exec_tithe(&account, amount_cents, &note),
            MudCommand::Look { target } => self.exec_look(target.as_deref()),
            MudCommand::Go { zone } => self.exec_go(&zone),
            MudCommand::Sync { batch_limit } => self.exec_sync(batch_limit).await,
            MudCommand::Audit { limit } => self.exec_audit(limit),
            MudCommand::Help => Ok(Self::help_text()),
        }
    }

    fn exec_forge(&self, customer: &str, amount_cents: u64, item: &str) -> Result<String> {
        let resolved_customer_id = self
            .storage
            .redb
            .lookup_customer(customer)?
            .unwrap_or_else(|| format!("uncached:{customer}"));

        let payload = serde_json::json!({
            "customer_id": resolved_customer_id,
            "line_items": [{
                "name": item,
                "rate": (amount_cents as f64) / 100.0,
                "quantity": 1
            }],
            "status": "draft"
        })
        .to_string();

        let xp_reward = 25;
        let draft = self.storage.redb.enqueue_draft(
            DraftKind::ForgeInvoice,
            self.org_id.clone(),
            payload,
            xp_reward,
        )?;

        let progress = self.storage.redb.get_progress()?;
        let line = format!(
            "[FORGE #{}] Invoice draft for '{}' (${:.2} — {}) queued (+{} XP on sync).",
            draft.id,
            customer,
            amount_cents as f64 / 100.0,
            item,
            xp_reward
        );

        self.storage.fjall.append_audit(
            draft.id,
            LogKind::DraftQueued,
            format!(
                "FORGE customer={} ({}) cents={} item={}",
                customer, resolved_customer_id, amount_cents, item
            ),
            None,
            false,
        )?;
        self.storage
            .fjall
            .append_transcript(draft.id, &progress.room, &line)?;

        Ok(line)
    }

    fn exec_tithe(&self, account: &str, amount_cents: u64, note: &str) -> Result<String> {
        let resolved_account_id = self
            .storage
            .redb
            .lookup_account(account)?
            .unwrap_or_else(|| format!("uncached:{account}"));

        let payload = serde_json::json!({
            "account_id": resolved_account_id,
            "amount": (amount_cents as f64) / 100.0,
            "description": note
        })
        .to_string();

        let xp_reward = 20;
        let draft = self.storage.redb.enqueue_draft(
            DraftKind::TitheExpense,
            self.org_id.clone(),
            payload,
            xp_reward,
        )?;

        let progress = self.storage.redb.get_progress()?;
        let line = format!(
            "[TITHE #{}] Expense draft to '{}' (${:.2} — {}) queued (+{} XP on sync).",
            draft.id,
            account,
            amount_cents as f64 / 100.0,
            note,
            xp_reward
        );

        self.storage.fjall.append_audit(
            draft.id,
            LogKind::DraftQueued,
            format!(
                "TITHE account={} ({}) cents={} note={}",
                account, resolved_account_id, amount_cents, note
            ),
            None,
            false,
        )?;
        self.storage
            .fjall
            .append_transcript(draft.id, &progress.room, &line)?;

        Ok(line)
    }

    fn exec_look(&self, target: Option<&str>) -> Result<String> {
        let progress = self.storage.redb.get_progress()?;
        let (pending_count, dlq_count) = self.storage.redb.queue_counts()?;
        let backoff = self.storage.redb.get_backoff()?;

        let room_desc = match progress.room.as_str() {
            "Invoice Citadel" => {
                "Anvils glow with unbilled retainers. Exits: [vault], [sanctum]."
            }
            "Expense Vault" => {
                "Iron coffers tally outgoing vendor tithes. Exits: [citadel], [sanctum]."
            }
            "Ledger Sanctum" => {
                "Crystal ledgers mirror Zoho Books balance sheets. Exits: [citadel], [vault]."
            }
            _ => "A quiet stone crossroads in the accounting realm.",
        };

        let target_detail = if let Some(t) = target {
            if let Some(cid) = self.storage.redb.lookup_customer(t)? {
                format!("\n  -> Cached Customer '{t}': {cid}")
            } else if let Some(aid) = self.storage.redb.lookup_account(t)? {
                format!("\n  -> Cached Account '{t}': {aid}")
            } else {
                format!("\n  -> '{t}' is not cached in redb yet.")
            }
        } else {
            String::new()
        };

        let backoff_note = if backoff.consecutive_failures > 0 {
            format!(" | Backoff failures: {}", backoff.consecutive_failures)
        } else {
            String::new()
        };

        let output = format!(
            "== {} == (Lv.{} | {} XP)\n{}\nQueue: {} pending, {} DLQ{}{}",
            progress.room,
            progress.level,
            progress.xp,
            room_desc,
            pending_count,
            dlq_count,
            backoff_note,
            target_detail
        );

        self.storage.fjall.append_transcript(
            progress.next_draft_id,
            &progress.room,
            format!("[LOOK] target={}", target.unwrap_or("room")),
        )?;

        Ok(output)
    }

    fn exec_go(&self, zone: &str) -> Result<String> {
        let canonical = match zone.to_ascii_lowercase().as_str() {
            "citadel" | "invoice" | "invoices" => "Invoice Citadel",
            "vault" | "expense" | "expenses" => "Expense Vault",
            "sanctum" | "ledger" => "Ledger Sanctum",
            other => bail!("Unknown zone '{other}'. Valid zones: citadel, vault, sanctum."),
        };

        let mut progress = self.storage.redb.get_progress()?;
        progress.room = canonical.to_string();
        self.storage.redb.save_progress(&progress)?;

        let line = format!("You travel to {canonical}.");
        self.storage
            .fjall
            .append_transcript(progress.next_draft_id, canonical, &line)?;

        Ok(line)
    }

    async fn exec_sync(&self, batch_limit: usize) -> Result<String> {
        let synced = self.syncer.drain_now(batch_limit).await?;
        let progress = self.storage.redb.get_progress()?;
        let (remaining, dlq) = self.storage.redb.queue_counts()?;

        let line = format!(
            "[SYNC] Flushed {synced} draft(s) to Zoho Books. Remaining: {remaining} pending, {dlq} DLQ | Lv.{} ({} XP).",
            progress.level, progress.xp
        );
        self.storage
            .fjall
            .append_transcript(progress.next_draft_id, &progress.room, &line)?;

        Ok(line)
    }

    fn exec_audit(&self, limit: usize) -> Result<String> {
        let events = self.storage.fjall.recent_audit_events(limit)?;
        if events.is_empty() {
            return Ok("No audit events recorded in fjall yet.".to_string());
        }

        let mut lines = vec![format!("Last {} fjall audit event(s):", events.len())];
        for ev in events {
            let zoho_tag = ev
                .zoho_entity_id
                .as_deref()
                .map(|id| format!(" [zoho:{id}]"))
                .unwrap_or_default();
            lines.push(format!(
                "  #{:<4} {:?} — {}{}",
                ev.seq_id, ev.kind, ev.detail, zoho_tag
            ));
        }
        Ok(lines.join("\n"))
    }

    fn help_text() -> String {
        [
            "Commands:",
            "  forge <customer> <amount> <item>  Queue an offline Zoho invoice draft",
            "  tithe <account> <amount> <note>   Queue an offline Zoho expense draft",
            "  look [customer|account]           Inspect current room, queue, and redb cache",
            "  go <citadel|vault|sanctum>        Move between accounting zones",
            "  sync [batch_limit]                Flush queued redb drafts to Zoho Books",
            "  audit [count]                     Read recent audit events from fjall",
        ]
        .join("\n")
    }
}

fn parse_dollars_to_cents(raw: &str) -> Result<u64> {
    let cleaned = raw.trim().trim_start_matches('$');
    let parts: Vec<&str> = cleaned.split('.').collect();
    match parts.as_slice() {
        [whole] => {
            let dollars: u64 = whole.parse().map_err(|_| anyhow!("Invalid amount '{raw}'"))?;
            Ok(dollars * 100)
        }
        [whole, frac] if frac.len() <= 2 => {
            let dollars: u64 = if whole.is_empty() {
                0
            } else {
                whole.parse().map_err(|_| anyhow!("Invalid amount '{raw}'"))?
            };
            let padded = format!("{frac:0<2}");
            let cents: u64 = padded
                .parse()
                .map_err(|_| anyhow!("Invalid cents in '{raw}'"))?;
            Ok(dollars * 100 + cents)
        }
        _ => bail!("Invalid currency format '{raw}' (expected e.g. 49.95 or 100)"),
    }
}

fn tokenize_shell_words(input: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in input.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }

    if in_quotes {
        bail!("Unclosed quote in command input");
    }
    if !current.is_empty() {
        out.push(current);
    }
    Ok(out)
}
