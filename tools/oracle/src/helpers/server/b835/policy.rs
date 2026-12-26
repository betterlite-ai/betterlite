use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_effective_fields::error::ModelFieldError;
use betterlite_server_management::model_patch::ports::{MemberGrant, MemberMarker, PatchPolicy};
use betterlite_server_management::model_team_assignment::json::text_field;
use betterlite_server_management::model_team_assignment::types::StoredDeployment;

use super::Denial;

pub(super) struct FakePolicy {
    pub(super) denial: Denial,
}

#[async_trait]
impl PatchPolicy for FakePolicy {
    async fn check_credential_name(
        &self,
        incoming: Option<&JsonObject>,
        _existing: Option<&JsonObject>,
    ) -> Result<(), ModelFieldError> {
        match self.denial {
            Denial::CredentialMissing => {
                let name = incoming
                    .and_then(|params| text_field(params, "litellm_credential_name"))
                    .unwrap_or("ghost-credential");
                Err(ModelFieldError::CredentialNotFound {
                    credential_name: name.to_owned(),
                })
            }
            Denial::Allowed | Denial::Unauthorized => Ok(()),
        }
    }

    fn check_strategy(
        &self,
        _incoming: Option<&JsonObject>,
        _existing: Option<&JsonObject>,
    ) -> Result<(), ModelFieldError> {
        Ok(())
    }

    fn member_marker(
        &self,
        _incoming: Option<&JsonObject>,
        _existing: &StoredDeployment,
        grant: MemberGrant,
    ) -> MemberMarker {
        match grant {
            MemberGrant::MemberAutoRouter => MemberMarker::Set,
            MemberGrant::Standard => MemberMarker::Unchanged,
        }
    }
}
