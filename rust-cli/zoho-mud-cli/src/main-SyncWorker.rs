// In src/main.rs (on SyncWorker)
impl SyncWorker {
    pub async fn warm_caches(&self) -> Result<(usize, usize)> {
        let _guard = self.drain_lock.lock().await;

        let now = now_ms();
        let backoff = self.storage.redb.get_backoff()?;
        if backoff.next_allowed_at_ms > now {
            bail!("Sync worker is in backoff until {}", backoff.next_allowed_at_ms);
        }

        let (mut token, mut api_domain) = self.get_access_token(false).await?;
        let contacts_val = match self
            .fetch_zoho_collection(&api_domain, &token, "contacts")
            .await?
        {
            FetchOutcome::Ok(v) => v,
            FetchOutcome::Unauthorized => {
                let refreshed = self.get_access_token(true).await?;
                token = refreshed.0;
                api_domain = refreshed.1;
                match self
                    .fetch_zoho_collection(&api_domain, &token, "contacts")
                    .await?
                {
                    FetchOutcome::Ok(v) => v,
                    FetchOutcome::Unauthorized => bail!("Unauthorized fetching Zoho contacts"),
                }
            }
        };

        let accounts_val = match self
            .fetch_zoho_collection(&api_domain, &token, "chartofaccounts")
            .await?
        {
            FetchOutcome::Ok(v) => v,
            FetchOutcome::Unauthorized => {
                let refreshed = self.get_access_token(true).await?;
                match self
                    .fetch_zoho_collection(&refreshed.1, &refreshed.0, "chartofaccounts")
                    .await?
                {
                    FetchOutcome::Ok(v) => v,
                    FetchOutcome::Unauthorized => bail!("Unauthorized fetching Zoho chart of accounts"),
                }
            }
        };

        let mut customer_count = 0usize;
        if let Some(list) = contacts_val["contacts"].as_array() {
            for c in list {
                let Some(id) = c["contact_id"].as_str() else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                if let Some(name) = c["contact_name"].as_str().filter(|s| !s.trim().is_empty()) {
                    self.storage.redb.cache_customer(name, id)?;
                    let slug = slug_alias(name);
                    if !slug.is_empty() && slug != name {
                        self.storage.redb.cache_customer(&slug, id)?;
                    }
                    customer_count += 1;
                }
            }
        }

        let mut account_count = 0usize;
        if let Some(list) = accounts_val["chartofaccounts"].as_array() {
            for a in list {
                let Some(id) = a["account_id"].as_str() else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                if let Some(name) = a["account_name"].as_str().filter(|s| !s.trim().is_empty()) {
                    self.storage.redb.cache_account(name, id)?;
                    let slug = slug_alias(name);
                    if !slug.is_empty() && slug != name {
                        self.storage.redb.cache_account(&slug, id)?;
                    }
                    if let Some(code) = a["account_code"].as_str().filter(|s| !s.trim().is_empty()) {
                        self.storage.redb.cache_account(code.trim(), id)?;
                    }
                    account_count += 1;
                }
            }
        }

        self.storage.redb.save_backoff(&BackoffState::default())?;
        self.storage.fjall.append_audit(
            0,
            LogKind::AuthRefreshed,
            format!(
                "Cached {customer_count} Zoho contacts and {account_count} accounts into redb"
            ),
            None,
            true,
        )?;

        Ok((customer_count, account_count))
    }

    async fn fetch_zoho_collection(
        &self,
        api_domain: &str,
        access_token: &str,
        resource: &str,
    ) -> Result<FetchOutcome> {
        let url = format!(
            "{}/books/v4/{}?organization_id={}",
            api_domain.trim_end_matches('/'),
            resource,
            self.org_id
        );
        let resp = self.http.get(&url).bearer_auth(access_token).send().await?;
        let status = resp.status();
        if status.as_u16() == 401 {
            return Ok(FetchOutcome::Unauthorized);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("Zoho GET {resource} failed ({status}): {body}");
        }
        let val: serde_json::Value = resp.json().await?;
        Ok(FetchOutcome::Ok(val))
    }
}

#[async_trait]
impl SyncTrigger for SyncWorker {
    async fn drain_now(&self, batch_limit: usize) -> Result<usize> {
        self.drain_once(batch_limit).await
    }

    async fn warm_caches(&self) -> Result<(usize, usize)> {
        self.warm_caches().await
    }
}

enum FetchOutcome {
    Ok(serde_json::Value),
    Unauthorized,
}

fn slug_alias(label: &str) -> String {
    label
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .split('_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}
