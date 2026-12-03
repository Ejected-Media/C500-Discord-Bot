// In src/mud/commands.rs
#[async_trait]
pub trait SyncTrigger: Send + Sync {
    async fn drain_now(&self, batch_limit: usize) -> Result<usize>;
    async fn warm_caches(&self) -> Result<(usize, usize)>;
}
