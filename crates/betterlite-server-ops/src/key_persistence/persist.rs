use betterlite_auth::auth_context_sources::sso::abbreviate_api_key;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use betterlite_db::key_user_writes::{KeyUserWrites, UserUpdate, WritePorts};
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::GenericClient;
use secrecy::{ExposeSecret as _, SecretString};

use betterlite_server_management::access_group_sync::cache::AccessGroupCache;
use betterlite_server_management::access_group_sync::key::{
    KeyMembershipDatabase, sync_key_access_groups,
};
use betterlite_server_management::key_policy_fields::rotation::{
    RotationSwitches, set_key_rotation_fields,
};
use betterlite_server_management::key_policy_fields::zulu_datetime;

use super::Row;
use super::error::{GenerationFailure, KeyPersistenceError};
use super::generation::Prepared;
use super::input::{GenerateKeyInput, QueryType, RequestType, TableName};
use super::json::router_settings;
use super::saved_token::saved_token;
use super::settings::KeyPersistenceState;
use super::writes::{key_write, user_write};

pub(super) async fn write_rows<Database, Cache>(
    store: &PostgresStore,
    state: &KeyPersistenceState<'_, Database, Cache>,
    input: &GenerateKeyInput,
    prepared: Prepared,
) -> Result<Row, KeyPersistenceError>
where
    Database: KeyMembershipDatabase + ?Sized,
    Cache: AccessGroupCache + ?Sized,
{
    write_inner(store, state, input, prepared)
        .await
        .map_err(KeyPersistenceError::caught)
}

async fn write_inner<Database, Cache>(
    store: &PostgresStore,
    state: &KeyPersistenceState<'_, Database, Cache>,
    input: &GenerateKeyInput,
    prepared: Prepared,
) -> Result<Row, GenerationFailure>
where
    Database: KeyMembershipDatabase + ?Sized,
    Cache: AccessGroupCache + ?Sized,
{
    let Prepared {
        token,
        user_data,
        mut key_data,
    } = prepared;
    decorate(state, input, &token, &mut key_data)?;
    saved_token(&key_data).map(drop)?;
    let client = store.session().await?;
    let writes = KeyUserWrites {
        client: &client,
        ports: WritePorts {
            clock: state.ports.clock,
            jitter: state.ports.jitter,
            pause: state.ports.pause,
            sink: state.ports.sink,
        },
    };
    write_user(&writes, input, &user_data, &mut key_data).await?;
    if input.table_name == Some(TableName::User) {
        return Ok(user_data);
    }
    let secret = SecretString::from(token);
    let response = writes.insert_key(&secret, &key_write(&key_data)?).await?;
    attach_inserted(&mut key_data, &response, state, input).await?;
    Ok(finish(key_data, user_data, input))
}

// rotation and the abbreviated key name are added inside the source's try, so their failures are a 500.
pub(super) fn decorate<Database, Cache>(
    state: &KeyPersistenceState<'_, Database, Cache>,
    input: &GenerateKeyInput,
    token: &str,
    key_data: &mut Row,
) -> Result<(), GenerationFailure>
where
    Database: ?Sized,
    Cache: ?Sized,
{
    set_key_rotation_fields(
        key_data,
        RotationSwitches {
            auto_rotate: input.auto_rotate.unwrap_or(false),
            store_virtual_keys: state.settings.store_virtual_keys,
        },
        input.rotation_interval.as_deref(),
        None,
        state.clock,
    )?;
    if state.settings.disable_key_name {
        return Ok(());
    }
    let name = abbreviate_api_key(
        &SecretString::from(token.to_owned()),
        state.settings.minimum_custom_key_length,
    );
    key_data.insert("key_name".to_owned(), JsonData::String(name));
    Ok(())
}

async fn write_user<Client>(
    writes: &KeyUserWrites<'_, Client>,
    input: &GenerateKeyInput,
    user_data: &Row,
    key_data: &mut Row,
) -> Result<(), GenerationFailure>
where
    Client: GenericClient + Sync,
{
    if input.table_name.is_some() && input.table_name != Some(TableName::User) {
        return Ok(());
    }
    match input.query_type {
        QueryType::InsertData => {
            let inserted = writes.insert_user(&user_write(user_data)?).await?;
            // the inserted user's models fill an empty key model list
            if !inserted.models.is_empty() && input.models.is_empty() {
                key_data.insert("models".to_owned(), JsonData::Array(inserted.models));
            }
        }
        QueryType::UpdateData => {
            let update_fields = input
                .update_key_values
                .as_ref()
                .map(|values| jsonify_object(values, &SerdeJsonEncoder))
                .map(|values| user_write(&values))
                .transpose()?;
            let request = UserUpdate {
                user_id: None,
                fields: user_write(user_data)?,
                update_fields,
                custom_update_fields: None,
            };
            let _updated = writes.update_user(&request).await?;
        }
    }
    Ok(())
}

// The inserted key's hash, budget relation and timestamps, then the group sync with the requested ids.
async fn attach_inserted<Database, Cache>(
    key_data: &mut Row,
    response: &LiteLLMVerificationToken,
    state: &KeyPersistenceState<'_, Database, Cache>,
    input: &GenerateKeyInput,
) -> Result<(), GenerationFailure>
where
    Database: KeyMembershipDatabase + ?Sized,
    Cache: AccessGroupCache + ?Sized,
{
    let token_hash = response
        .token
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned());
    key_data.insert(
        "token_id".to_owned(),
        token_hash
            .as_deref()
            .map_or(JsonData::Null, |text| JsonData::String(text.to_owned())),
    );
    if let Some(hash) = &token_hash {
        sync_key_access_groups(
            state.membership,
            state.cache,
            hash,
            None,
            input.access_group_ids.as_deref(),
        )
        .await?;
    }
    let relation = response
        .litellm_budget_table
        .as_ref()
        .map_or(JsonData::Null, |payload| {
            JsonData::Object(payload.0.clone())
        });
    key_data.insert("litellm_budget_table".to_owned(), relation);
    key_data.insert(
        "created_at".to_owned(),
        timestamp(response.created_at.as_ref()),
    );
    key_data.insert(
        "updated_at".to_owned(),
        timestamp(response.updated_at.as_ref()),
    );
    Ok(())
}

fn timestamp(value: Option<&Timestamp>) -> JsonData {
    value.map_or(JsonData::Null, |moment| {
        JsonData::String(zulu_datetime((*moment).utc()))
    })
}

pub(super) fn finish(mut key_data: Row, user_data: Row, input: &GenerateKeyInput) -> Row {
    let stored = key_data
        .get("router_settings")
        .cloned()
        .unwrap_or(JsonData::Null);
    key_data.insert("router_settings".to_owned(), router_settings(&stored));
    key_data.insert(
        "budget_id".to_owned(),
        input
            .budget_id
            .as_deref()
            .map_or(JsonData::Null, |text| JsonData::String(text.to_owned())),
    );
    if input.request_type == RequestType::User {
        key_data.extend(user_data);
    }
    key_data
}
