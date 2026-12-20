use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::{Payload, key::LiteLLMVerificationToken};
use betterlite_server_base::key_fields::bulk::{
    BulkUpdateKeyResponse, BulkUpdateTeamKeysRequest, SuccessfulKeyUpdate,
};
use betterlite_server_base::key_fields::decode::{TypedValue, decode_group};
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use betterlite_server_base::management_guards::caller::check_passthrough_routes;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;

use super::{Batch, error::BulkError, failure::failed, request::Item, rows::StoredKey, selection};

pub async fn bulk_update_team_keys(
    data: &BulkUpdateTeamKeysRequest,
    batch: &Batch<'_>,
) -> Result<BulkUpdateKeyResponse, BulkError> {
    let selected = selection::select(data, batch).await?;
    let synthetic: LiteLLMVerificationToken = decode_group(&BTreeMap::from([
        (
            String::from("token"),
            JsonData::String(String::from("__team_scope_auth_check__")),
        ),
        (
            String::from("team_id"),
            JsonData::String(data.team_id.clone()),
        ),
        (String::from("models"), JsonData::Array(Vec::new())),
    ]))?;
    if !batch.admin {
        let anchor = selected.anchor.as_ref().unwrap_or(&synthetic);
        batch.runtime.authorize(anchor).await?;
    }
    let metadata = data
        .update_fields
        .metadata
        .as_ref()
        .and_then(Option::as_ref)
        .map(|value| JsonData::Object(value.0.clone()));
    check_passthrough_routes(batch.principal, None, metadata.as_ref(), "key")?;
    if selected.keys.is_empty() {
        return Err(BulkError::Http {
            status: 404,
            message: "no keys found in the team",
        });
    }
    execute(data, batch, selected).await
}

async fn execute(
    data: &BulkUpdateTeamKeysRequest,
    batch: &Batch<'_>,
    selected: selection::Selected,
) -> Result<BulkUpdateKeyResponse, BulkError> {
    let mut response = BulkUpdateKeyResponse {
        total_requested: i64::try_from(selected.keys.len())?,
        successful_updates: Vec::new(),
        failed_updates: Vec::new(),
    };
    let patch = data.update_fields.project()?.supplied;
    for key in selected.keys {
        let existing = selected
            .rows
            .get(&hash_token_if_needed(key.expose_secret()));
        let mut fields = patch.clone();
        fields.insert(
            String::from("team_id"),
            JsonData::String(data.team_id.clone()),
        );
        fields.insert(
            String::from("key"),
            JsonData::String(key.expose_secret().to_owned()),
        );
        let item = Item {
            key,
            fields: TypedValue {
                json: JsonData::Object(fields),
            },
        };
        update(batch, &mut response, item, existing).await;
    }
    Ok(response)
}

async fn update(
    batch: &Batch<'_>,
    response: &mut BulkUpdateKeyResponse,
    item: Item,
    existing: Option<&StoredKey>,
) {
    let outcome = match existing {
        Some(stored) => batch.runtime.update(&item, Some(stored.row.clone())).await,
        None => Err(BulkError::Http {
            status: 404,
            message: "key was not found in the selected team",
        }),
    };
    match outcome {
        Ok(row) => response.successful_updates.push(SuccessfulKeyUpdate {
            key: item.key,
            key_info: Payload(row),
        }),
        Err(error) => {
            let info = existing.map(|stored| stored.snapshot.clone());
            response.failed_updates.push(failed(item.key, &error, info));
        }
    }
}
