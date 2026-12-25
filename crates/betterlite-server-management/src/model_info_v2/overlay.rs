use async_trait::async_trait;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigOverlayPortError {
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("the config could not be reloaded")]
    Reload,
    #[error("the pass-through endpoints could not be served")]
    PassThrough,
}

// proxy_config.get_config: the handler awaits the reload and drops the config it answers, so the port only reports whether it ran.
#[async_trait]
pub trait ConfigOverlayPort: Send + Sync {
    async fn reload_config(&self) -> Result<(), ConfigOverlayPortError>;
}
