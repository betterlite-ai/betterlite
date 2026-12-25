use async_trait::async_trait;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::credential_store::CredentialStore;
use betterlite_server_management::model_effective_fields::error::ModelFieldError;
use betterlite_server_management::model_patch::ports::{MemberGrant, MemberMarker, PatchPolicy};
use betterlite_server_management::model_team_assignment::types::StoredDeployment as PatchDeployment;

use crate::credentials::registry::CredentialRegistry;
use crate::model_effective_fields::credential::{
    CredentialSources, check_credential_name as credential_name_check,
};
use crate::model_effective_fields::stored::StoredDeployment;
use crate::model_effective_fields::strategy::{
    RouterMarker, WriteGrant, check_strategy_router_write, member_router_marker,
};

// The B1213 checks the patch runs before its write: the credential lookup, the strategy guard and the marker.
pub(super) struct RoutePolicy<'policy> {
    pub(super) cipher: &'policy DbCipher,
    pub(super) registry: &'policy CredentialRegistry,
    pub(super) credentials: &'policy dyn CredentialStore,
}

#[async_trait]
impl PatchPolicy for RoutePolicy<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn check_credential_name(
        &self,
        incoming: Option<&JsonObject>,
        existing: Option<&JsonObject>,
    ) -> Result<(), ModelFieldError> {
        let sources = CredentialSources {
            cipher: self.cipher,
            registry: self.registry,
            store: self.credentials,
        };
        credential_name_check(incoming, existing, &sources).await
    }

    #[cfg_attr(test, mutants::skip)]
    fn check_strategy(
        &self,
        incoming: Option<&JsonObject>,
        existing: Option<&JsonObject>,
    ) -> Result<(), ModelFieldError> {
        check_strategy_router_write(self.cipher, incoming, existing)
    }

    #[cfg_attr(test, mutants::skip)]
    fn member_marker(
        &self,
        incoming: Option<&JsonObject>,
        existing: &PatchDeployment,
        grant: MemberGrant,
    ) -> MemberMarker {
        let stored = StoredDeployment {
            model_id: existing.model_id.clone(),
            model_name: existing.model_name.clone(),
            litellm_params: existing.litellm_params.clone(),
            model_info: existing.model_info.clone(),
            blocked: existing.blocked,
        };
        let write_grant = match grant {
            MemberGrant::MemberAutoRouter => WriteGrant::MemberAutoRouter,
            MemberGrant::Standard => WriteGrant::Standard,
        };
        match member_router_marker(self.cipher, incoming, &stored, write_grant) {
            RouterMarker::Set => MemberMarker::Set,
            RouterMarker::Cleared => MemberMarker::Cleared,
            RouterMarker::Unchanged => MemberMarker::Unchanged,
        }
    }
}
