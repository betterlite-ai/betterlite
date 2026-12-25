use crate::sso_identity_bridge::warnings::{RetentionCheck, warn_if_id_jag_capture_gap};
use async_trait::async_trait;
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;

#[async_trait]
pub trait CaptureDiagnostic: Send + Sync {
    async fn check(&self);
}

pub struct Capture<C> {
    pub providers: SsoIdentityBridgeSettings,
    pub retention: C,
}

#[async_trait]
impl<C: RetentionCheck + Send + Sync> CaptureDiagnostic for Capture<C> {
    async fn check(&self) {
        warn_if_id_jag_capture_gap(&self.providers, &self.retention).await;
    }
}
