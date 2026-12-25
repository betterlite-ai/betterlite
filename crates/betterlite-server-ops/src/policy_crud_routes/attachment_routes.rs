use std::sync::{Arc, Mutex};

use axum::Router as AxumRouter;
use axum::routing::{get, post};
use betterlite_db::policy_persistence::attachment_list::get_all_attachments_from_db;
use betterlite_db::policy_persistence::attachment_retrieval::get_attachment_by_id_from_db;
use betterlite_db::policy_persistence::policy_list::get_all_policies_from_db;
use betterlite_db::policy_persistence::{AttachmentStore, PolicyStore};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::records::attachment::{
    PolicyAttachmentCreateRequest, PolicyAttachmentDBResponse,
};
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::{AliasDatabase, ModelRouter};
use chrono::{DateTime, Utc};
use thiserror::Error;

use super::attachment_create::create_attachment;
use super::attachment_delete::delete_attachment;
use super::attachment_get::get_attachment;
use super::attachment_list::list_attachments;
use super::error::{PolicyCrudError, logged};
use super::{CrudError, PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState};

pub(super) fn attachment_router<Client, Guardrails, Database, Router>()
-> AxumRouter<Arc<PolicyCrudState<Client, Guardrails, Database, Router>>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    AxumRouter::new()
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

pub(super) async fn database_attachments<Client>(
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

pub(super) async fn existing_attachment<Client>(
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

pub(super) async fn ensure_production_policy<Client>(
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

#[derive(Debug, Error)]
pub(super) enum ScopeValidationError {
    #[error("{message}")]
    Invalid { message: String },
}

pub(super) async fn validate_scope<Guardrails, Database, Router>(
    validator: &PolicyValidator<Guardrails, Database, Router>,
    request: &PolicyAttachmentCreateRequest,
) -> Result<(), ScopeValidationError>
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
    Err(ScopeValidationError::Invalid {
        message: errors
            .iter()
            .map(|error| error.message.as_str())
            .collect::<Vec<_>>()
            .join(" | "),
    })
}
