use super::BridgePrep;
use crate::mcp::active_subjects::SubjectStore;
use crate::mcp::active_subjects::revalidate::SubjectRevalidation as _;
use crate::mcp::credential_write::JwtAdmission;
use betterlite_mcp::bridge_credentials::{BridgeRefreshResult, open_bridge_refresh_envelope};
use betterlite_mcp::bridge_mint::error::{BridgeMintError, refresh_error_from_failure};
use betterlite_mcp::bridge_mint::finish::{BridgeMintReady, BridgeRefreshReady};
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret as _;
use std::future::Future;
mod tests;

pub trait RefreshPreparation {
    fn prepare_bridge_refresh(
        &self,
        server_id: &str,
        refresh_value: Option<&str>,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<BridgeRefreshReady, BridgeMintError>> + Send;
}
impl<S, J> RefreshPreparation for BridgePrep<S, J>
where
    S: SubjectStore,
    J: JwtAdmission,
{
    async fn prepare_bridge_refresh(
        &self,
        server_id: &str,
        refresh_value: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<BridgeRefreshReady, BridgeMintError> {
        let master = self
            .settings
            .master_key
            .as_ref()
            .filter(|key| !key.expose_secret().is_empty())
            .ok_or(BridgeMintError::NotConfigured)?;
        let value = refresh_value
            .filter(|candidate| !candidate.is_empty())
            .ok_or(BridgeMintError::InvalidRefresh)?;
        let keys = self
            .settings
            .derived_keys
            .envelope(master)
            .await
            .map_err(|_error| BridgeMintError::NotConfigured)?;
        let BridgeRefreshResult::BridgeRefreshOpened { identity, refresh } =
            open_bridge_refresh_envelope(value, &keys, now, server_id)
        else {
            return Err(BridgeMintError::InvalidRefresh);
        };
        if let Some(failure) = self.subjects.revalidate_subject(&identity).await {
            return Err(refresh_error_from_failure(failure));
        }
        Ok(BridgeRefreshReady {
            ready: BridgeMintReady {
                identity,
                keys: keys.as_ref().clone(),
            },
            upstream_refresh_token: refresh.refresh_token,
            upstream_scope: refresh.scope,
        })
    }
}
