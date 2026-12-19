use std::sync::Arc;

use axum::Extension;
use axum::body::{Bytes, to_bytes};
use axum::extract::State;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_server_management::scim_projections::directory::Metadata;
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_projections::user::ScimUserSource;
use betterlite_server_management::scim_records::user::User;
use betterlite_server_management::scim_role_settings::data::ScimUserData;
use betterlite_server_management::user_management::fields::Fields;
use serde::{Deserialize, Serialize};
use tokio_util::task::TaskTracker;

use super::Session;
use super::error::LifecycleError;
use crate::routes::user_management;

#[derive(Serialize)]
struct Signup {
    user_id: String,
    user_email: Option<String>,
    user_alias: Option<String>,
    teams: Option<Vec<String>>,
    metadata: Metadata,
    user_role: UserRole,
    auto_create_key: bool,
}

#[derive(Deserialize)]
struct Created {
    user_id: String,
    user_email: Option<String>,
    user_alias: Option<String>,
    metadata: Option<Payload>,
    teams: Option<Vec<String>>,
}

impl Session<'_> {
    // LiteLLM's SCIM POST awaits the /user/new endpoint itself, so its failures answer as that route does.
    pub(super) async fn create(
        &self,
        id: String,
        data: ScimUserData,
        metadata: Metadata,
        role: UserRole,
        tasks: &TaskTracker,
    ) -> Result<User, LifecycleError> {
        let signup = Signup {
            user_id: id,
            user_email: data.user_email,
            user_alias: data.user_alias,
            teams: (!data.teams.is_empty()).then_some(data.teams),
            metadata,
            user_role: role,
            auto_create_key: false,
        };
        let fields = Fields::from([(
            "user_role".to_owned(),
            JsonData::String(UserRole::ProxyAdmin.to_string()),
        )]);
        let admin = UserAPIKeyAuth::construct(AuthInput::Dict(fields))?;
        let response = Box::pin(user_management::create(
            State(Arc::clone(&self.service.engine)),
            None,
            Some(Extension(admin)),
            Extension(tasks.clone()),
            Bytes::from(serde_json::to_vec(&signup)?),
        ))
        .await;
        if !response.status().is_success() {
            return Err(LifecycleError::Create(Box::new(response)));
        }
        let body = to_bytes(response.into_body(), ApiLimits::default().max_json_bytes).await?;
        let created: Created = serde_json::from_slice(&body)?;
        let source = ScimUserSource {
            user_id: &created.user_id,
            user_email: created.user_email.as_deref(),
            user_alias: created.user_alias.as_deref(),
            metadata: created.metadata.as_ref().map(|value| &value.0),
            teams: created.teams.as_deref().unwrap_or_default(),
            created_at: None,
            updated_at: None,
        };
        let lookups = ScimLookups { store: self.store };
        Ok(lookups.project_stored_user(&source).await?.user)
    }
}
