use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::record::DbRecord;
use betterlite_db::key_user_writes::{KeyUpdateResult, hash::hash_token_if_needed};
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use secrecy::ExposeSecret;

use super::{UpdateContext, error::UpdateError};
use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_events::types::UpdatedEvent;
use crate::key_patch_fields::accessors::handle_update_object_permission as write_permission; // ast-grep-ignore: no-long-names - shared B894 entry point
use crate::key_patch_fields::accessors::{require_prisma_client, resolve_token_to_update};
use crate::key_patch_fields::{Row, string_of};

pub(super) async fn execute(
    context: &UpdateContext<'_>,
    request: UpdateKeyRequest,
    existing: LiteLLMVerificationToken,
    mut patch: Row,
) -> Result<Row, UpdateError> {
    let client = require_prisma_client(context.deps.client)?;
    write_permission(
        &mut patch,
        existing.object_permission_id.as_deref(),
        client,
        context.effects.registry(),
    )
    .await?;
    let key = request
        .base
        .key_fields
        .key
        .as_ref()
        .and_then(Option::as_ref)
        .ok_or(UpdateError::Value("key is required"))?;
    let response = context.effects.write(key, &patch).await?;
    let new_permission = patch.get("object_permission_id").and_then(string_of);
    context
        .effects
        .evict_permissions([existing.object_permission_id.as_deref(), new_permission])
        .await;
    context
        .effects
        .evict_key(&hash_token_if_needed(key.expose_secret()))
        .await;
    sync(context, &request, &existing).await?;
    finish(context, request, existing, response.as_ref())
}

async fn sync(
    context: &UpdateContext<'_>,
    request: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
) -> Result<(), UpdateError> {
    let key = request
        .base
        .key_fields
        .key
        .as_ref()
        .and_then(Option::as_ref);
    let token = resolve_token_to_update(
        key.map(ExposeSecret::expose_secret),
        existing.token.as_ref().map(ExposeSecret::expose_secret),
    )?;
    let update = match &request.base.key_fields.access_group_ids {
        None => KeyAccessGroupUpdate::Absent,
        Some(None) => KeyAccessGroupUpdate::Cleared,
        Some(Some(groups)) => KeyAccessGroupUpdate::Groups(groups),
    };
    context
        .effects
        .sync(
            &hash_token_if_needed(token),
            update,
            existing.access_group_ids.as_deref(),
        )
        .await?;
    Ok(())
}

fn finish(
    context: &UpdateContext<'_>,
    request: UpdateKeyRequest,
    existing: LiteLLMVerificationToken,
    response: Option<&KeyUpdateResult>,
) -> Result<Row, UpdateError> {
    let mut returned = response
        .and_then(|result| result.stored.as_ref())
        .map(DbRecord::project)
        .unwrap_or_default();
    let event_response = response.map_or(JsonData::Null, |result| {
        JsonData::Object(Row::from([
            (
                String::from("token"),
                JsonData::String(result.token.expose_secret().to_owned()),
            ),
            (String::from("data"), JsonData::Object(returned.clone())),
        ]))
    });
    context.effects.schedule(
        UpdatedEvent {
            data: request,
            row: existing,
            response: event_response,
        },
        context.deps.caller.key_event_caller(),
        context.changed_by,
    );
    if response.is_none() {
        return Err(UpdateError::Value(
            "Failed to update key got response = None",
        ));
    }
    returned.remove("token");
    Ok(returned)
}
