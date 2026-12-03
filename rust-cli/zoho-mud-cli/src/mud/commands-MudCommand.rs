// Inside MudCommand enum
Cache,

// Inside MudCommand::parse match
"cache" | "warm" => Ok(MudCommand::Cache),

// Inside CommandHandler::execute match
MudCommand::Cache => self.exec_cache().await,

// Method on CommandHandler
async fn exec_cache(&self) -> Result<String> {
    let (customers, accounts) = self.syncer.warm_caches().await?;
    let progress = self.storage.redb.get_progress()?;
    let line = format!(
        "[CACHE] Warmed redb with {customers} customer(s) and {accounts} account(s)."
    );
    self.storage
        .fjall
        .append_transcript(progress.next_draft_id, &progress.room, &line)?;
    Ok(line)
}
