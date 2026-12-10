use uuid::Uuid;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::model_team_assignment::json::text_field;
use crate::model_team_assignment::types::{StoredDeployment, UpdateDeployment};

use super::ports::{MemberGrant, MemberMarker, PatchPolicy};

// patch_model after the member check: a marker the policy answers with replaces model_info, and a member write also
// drops the requested model_name and starts its model_info from the stored id alone.
pub fn effective_patch(
    patch: &UpdateDeployment,
    existing: &StoredDeployment,
    grant: MemberGrant,
    policy: &dyn PatchPolicy,
) -> UpdateDeployment {
    let marker = policy.member_marker(patch.litellm_params.as_ref(), existing, grant);
    let Some(member_auto_router) = marker.value() else {
        return patch.clone();
    };
    let member = grant == MemberGrant::MemberAutoRouter;
    let mut info = marker_info(patch, existing, member);
    info.insert(
        "member_auto_router".to_owned(),
        Json::Bool(member_auto_router),
    );
    UpdateDeployment {
        model_name: if member {
            None
        } else {
            patch.model_name.clone()
        },
        litellm_params: patch.litellm_params.clone(),
        model_info: Some(info),
        blocked: patch.blocked,
    }
}

// ModelInfo(id=db_model.model_info.id) for a member write, and the patch's own model_info for anyone else.
fn marker_info(patch: &UpdateDeployment, existing: &StoredDeployment, member: bool) -> JsonObject {
    if !member {
        if let Some(info) = &patch.model_info {
            return info.clone();
        }
    }
    stored_marker_info(existing)
}

// ModelInfo() over the stored id: its defaults are id, db_model false and member_auto_router false.
fn stored_marker_info(existing: &StoredDeployment) -> JsonObject {
    let id = text_field(&existing.model_info, "id")
        .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text(id));
    info.insert("db_model".to_owned(), Json::Bool(false));
    info.insert("member_auto_router".to_owned(), Json::Bool(false));
    info
}
