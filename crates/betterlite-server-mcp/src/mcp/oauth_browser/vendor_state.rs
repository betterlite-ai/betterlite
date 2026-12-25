use std::future::Future;

use betterlite_db::mcp_user_credentials::oauth_grant_state;
use betterlite_db::mcp_user_credentials::types::OAuthGrantState;
use betterlite_mcp::gateway_dcr::ports::{LookupVendorCredential, VendorCredentialState};
use chrono::{DateTime, Utc};

use super::ports::{CredentialRead, ReadFailure};

pub struct VendorState<'read, R: ?Sized> {
    pub(crate) read: &'read R,
    pub(crate) now: DateTime<Utc>,
    pub(crate) buffer_seconds: i64,
}

impl<R> VendorState<'_, R>
where
    R: CredentialRead + ?Sized,
{
    async fn state(&self, user_id: &str, server_id: &str) -> VendorCredentialState {
        let credential = match self.read.credential(user_id, server_id).await {
            Ok(credential) => credential,
            Err(ReadFailure::NoDatabase | ReadFailure::Failed) => {
                return VendorCredentialState::Unavailable;
            }
        };
        match oauth_grant_state(credential.as_ref(), self.now, self.buffer_seconds) {
            OAuthGrantState::Absent => VendorCredentialState::Absent,
            OAuthGrantState::Valid | OAuthGrantState::Refreshable => VendorCredentialState::Present,
        }
    }
}

impl<R> LookupVendorCredential for VendorState<'_, R>
where
    R: CredentialRead + ?Sized,
{
    fn lookup(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = VendorCredentialState> + Send {
        self.state(user_id, server_id)
    }
}

mod tests;
