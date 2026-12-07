use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;

use crate::key_management::caller::KeyCaller;
use crate::key_management::effects::KeyManagementEffects;

// A service account create never fails on its team read, so a non-admin caller with an unknown team continues with team=None.
pub(super) async fn lookup_team<E>(
    effects: &E,
    data: &GenerateKeyRequest,
    caller: &KeyCaller,
) -> Option<LiteLLMTeamTableCachedObj>
where
    E: KeyManagementEffects + ?Sized,
{
    let team_id = data.base.base.team_id.as_ref().and_then(Option::as_deref)?;
    match effects
        .lookup_team(team_id, caller.parent_otel_span.as_ref())
        .await
    {
        Ok(team) => Some(team),
        Err(error) => {
            tracing::debug!("Error getting team object in `/key/generate`: {error}");
            None
        }
    }
}

// The stamp runs only when metadata or its service_account_id is null, and keeps any non-null id as it was.
pub(super) fn stamp_service_account_id(data: &mut GenerateKeyRequest) {
    let existing = data
        .base
        .base
        .metadata
        .as_ref()
        .and_then(Option::as_ref)
        .map(|payload| payload.0.clone())
        .unwrap_or_default();
    let stamped = existing
        .get("service_account_id")
        .is_some_and(|value| !matches!(value, JsonData::Null));
    if stamped {
        return;
    }
    let alias = data
        .base
        .base
        .key_alias
        .as_ref()
        .and_then(Option::as_ref)
        .filter(|alias| !alias.is_empty());
    let service_account_id = alias
        .cloned()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut metadata = existing;
    metadata.insert(
        "service_account_id".to_owned(),
        JsonData::String(service_account_id),
    );
    data.base.base.metadata = Some(Some(Payload(metadata)));
}
