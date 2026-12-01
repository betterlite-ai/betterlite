use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::routing::{get, post};
use betterlite_db::policy_persistence::attachment_creation::add_attachment_to_db;
use betterlite_db::policy_persistence::attachment_deletion::delete_attachment_from_db;
use betterlite_db::policy_persistence::attachment_list::get_all_attachments_from_db;
use betterlite_db::policy_persistence::attachment_retrieval::get_attachment_by_id_from_db;
use betterlite_db::policy_persistence::policy_list::get_all_policies_from_db;
use betterlite_db::policy_persistence::{AttachmentStore, Deletion, PolicyStore};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::records::attachment::{
    PolicyAttachmentCreateRequest, PolicyAttachmentDBResponse, PolicyAttachmentListResponse,
};
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::{AliasDatabase, ModelRouter};
use chrono::{DateTime, Utc};

use super::config_view::config_attachment_response;
use super::error::{PolicyCrudError, logged};
use super::request::decode_attachment_create;
use super::routes::Caller;
use super::{
    CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState, Shared,
};

pub(super) fn attachment_router<Client, Guardrails, Database, Router>()
-> Router<Arc<PolicyCrudState<Client, Guardrails, Database, Router>>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    Router::new()
        .route(
            "/policies/attachments/list",
            get(list_attachments::<Client, Guardrails, Database, Router>),
        )
        .route(
            "/policies/attachments",
            post(create_attachment::<Client, Guardrails, Database, Router>),
        )
        .route(
            "/policies/attachments/{attachment_id}",
            get(get_attachment::<Client, Guardrails, Database, Router>)
                .delete(delete_attachment::<Client, Guardrails, Database, Router>),
        )
}

async fn list_attachments<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
) -> Result<Json<PolicyAttachmentListResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let Some(Extension(_context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
    let mut attachments = match state.database.as_deref() {
        Some(client) => database_attachments(client, state.attachments.as_ref(), state.now).await?,
        None => Vec::new(),
    };
    let registry = state
        .attachments
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for (index, attachment) in registry.config_attachments.iter().enumerate() {
        attachments.push(config_attachment_response(index, attachment));
    }
    let total_count = i64::try_from(attachments.len()).unwrap_or(i64::MAX);
    Ok(Json(PolicyAttachmentListResponse {
        attachments,
        total_count,
    }))
}

async fn create_attachment<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    body: Bytes,
) -> Result<Json<PolicyAttachmentDBResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let Some(Extension(context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
    let request = decode_attachment_create(&body)?;
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    ensure_production_policy(
        client,
        state.policies.as_ref(),
        state.now,
        &request.policy_name,
    )
    .await?;
    validate_scope(&state.validator, &request)
        .await
        .map_err(|message| PolicyCrudError::InvalidScope { message })?;
    let store = AttachmentStore {
        client,
        registry: state.attachments.as_ref(),
        now: state.now,
    };
    let created_by = context.principal.user.as_ref().map(|user| user.id.as_str());
    let created = insert_attachment(&store, &request, created_by).await?;
    Ok(Json(created))
}

async fn get_attachment<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Path(attachment_id): Path<String>,
) -> Result<Json<PolicyAttachmentDBResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let Some(Extension(_context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    let store = AttachmentStore {
        client,
        registry: state.attachments.as_ref(),
        now: state.now,
    };
    let attachment =
        existing_attachment(&store, &attachment_id, "Error getting policy attachment").await?;
    Ok(Json(attachment))
}

async fn delete_attachment<Client, Guardrails, Database, Router>(
    State(state): Shared<Client, Guardrails, Database, Router>,
    caller: Caller,
    Path(attachment_id): Path<String>,
) -> Result<Json<Deletion>, CrudError<Client>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    let Some(Extension(_context)) = caller else {
        return Err(PolicyCrudError::Unauthenticated);
    };
    let Some(client) = state.database.as_deref() else {
        return Err(PolicyCrudError::NoDatabase);
    };
    let store = AttachmentStore {
        client,
        registry: state.attachments.as_ref(),
        now: state.now,
    };
    existing_attachment(&store, &attachment_id, "Error deleting policy attachment").await?;
    let deleted = delete_attachment_from_db(&store, &attachment_id)
        .await
        .map_err(|error| {
            logged(
                "Error deleting policy attachment",
                PolicyCrudError::Attachment(error),
            )
        })?;
    Ok(Json(deleted))
}

async fn database_attachments<Client>(
    client: &Client,
    registry: &Mutex<AttachmentRegistry>,
    now: fn() -> DateTime<Utc>,
) -> Result<Vec<PolicyAttachmentDBResponse>, CrudError<Client>>
where
    Client: PolicyCrudClient,
{
    let store = AttachmentStore {
        client,
        registry,
        now,
    };
    get_all_attachments_from_db(&store).await.map_err(|error| {
        logged(
            "Error listing policy attachments",
            PolicyCrudError::Attachment(error),
        )
    })
}

async fn insert_attachment<Client>(
    store: &AttachmentStore<'_, Client>,
    request: &PolicyAttachmentCreateRequest,
    created_by: Option<&str>,
) -> Result<PolicyAttachmentDBResponse, CrudError<Client>>
where
    Client: PolicyCrudClient,
{
    add_attachment_to_db(store, request, created_by)
        .await
        .map_err(|error| {
            logged(
                "Error creating policy attachment",
                PolicyCrudError::Attachment(error),
            )
        })
}

async fn existing_attachment<Client>(
    store: &AttachmentStore<'_, Client>,
    attachment_id: &str,
    context: &str,
) -> Result<PolicyAttachmentDBResponse, CrudError<Client>>
where
    Client: PolicyCrudClient,
{
    get_attachment_by_id_from_db(store, attachment_id)
        .await
        .map_err(|error| logged(context, PolicyCrudError::Attachment(error)))?
        .ok_or_else(|| PolicyCrudError::AttachmentNotFound {
            attachment_id: attachment_id.to_owned(),
        })
}

async fn ensure_production_policy<Client>(
    client: &Client,
    policies: &Mutex<PolicyRegistry>,
    now: fn() -> DateTime<Utc>,
    policy_name: &str,
) -> Result<(), CrudError<Client>>
where
    Client: PolicyCrudClient,
{
    let store = PolicyStore {
        client,
        registry: policies,
        now,
    };
    let production = get_all_policies_from_db(&store, Some("production"))
        .await
        .map_err(|error| {
            logged(
                "Error creating policy attachment",
                PolicyCrudError::Policy(error),
            )
        })?;
    if production
        .iter()
        .any(|policy| policy.policy_name == policy_name)
    {
        return Ok(());
    }
    Err(PolicyCrudError::PolicyMissing {
        policy_name: policy_name.to_owned(),
    })
}

async fn validate_scope<Guardrails, Database, Router>(
    validator: &PolicyValidator<Guardrails, Database, Router>,
    request: &PolicyAttachmentCreateRequest,
) -> Result<(), String>
where
    Guardrails: Sync,
    Database: AliasDatabase + Sync,
    Router: ModelRouter + Sync,
{
    let errors = validator
        .find_invalid_scope_entries(
            &request.policy_name,
            request.teams.as_deref().unwrap_or_default(),
            request.keys.as_deref().unwrap_or_default(),
            request.models.as_deref().unwrap_or_default(),
        )
        .await;
    if errors.is_empty() {
        return Ok(());
    }
    Err(errors
        .iter()
        .map(|error| error.message.as_str())
        .collect::<Vec<_>>()
        .join(" | "))
}
