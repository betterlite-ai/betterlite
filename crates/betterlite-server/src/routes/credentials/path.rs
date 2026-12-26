use std::future::{Future, ready};

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::Method;
use axum::http::request::Parts;
use betterlite_config::credentials::{CredentialItem, CredentialValues};
use betterlite_db::resource_rows::credential::{
    CredentialBase, CredentialItemFields, UpdateCredentialItem,
};
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match::{RouteMatchError, decoded_route_path};
use crate::credentials::error::CredentialError;
use crate::credentials::masking::masked_values;
use crate::credentials::merge::{CredentialUpdate, update_db_credential};
use crate::credentials::request::{MAX_CREDENTIAL_BODY_BYTES, decode_credential_request};
use crate::credentials::state::CredentialState;

// Axum selects a lookup prefix before checking the method, so writes need the full name from the URI.
pub(super) struct Name(String);

impl FromRequestParts<CredentialState> for Name {
    type Rejection = RouteMatchError;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &CredentialState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let path = decoded_route_path(parts.uri.path());
        let name = path
            .as_deref()
            .and_then(|route| route.strip_prefix("/credentials/"));
        ready(
            name.map(|value| Self(value.to_owned()))
                .ok_or(RouteMatchError::Unrecognized),
        )
    }
}

#[derive(Serialize)]
pub(super) struct WriteReply {
    success: bool,
    message: &'static str,
}

// FastAPI accepts an empty name where Axum's wildcard requires at least one character.
pub(super) async fn empty_lookup(
    State(state): State<CredentialState>,
) -> Result<Json<CredentialItemFields>, CredentialError> {
    let item =
        state
            .registry
            .find_credential("")
            .ok_or_else(|| CredentialError::CredentialNotFound {
                credential_name: String::new(),
            })?;
    Ok(Json(CredentialItemFields {
        base: CredentialBase {
            credential_name: item.credential_name,
            credential_info: item.credential_info,
        },
        credential_values: masked_values(&item.credential_values),
    }))
}

pub(super) async fn write(
    State(state): State<CredentialState>,
    Name(name): Name,
    request: Request,
) -> Result<Json<WriteReply>, CredentialError> {
    let (parts, body) = request.into_parts();
    let message = if parts.method == Method::PATCH {
        let bytes = to_bytes(body, MAX_CREDENTIAL_BODY_BYTES)
            .await
            .map_err(|_error| CredentialError::BodyTooLarge)?;
        let change = decode_credential_request::<UpdateCredentialItem>(&bytes)?;
        let actor = parts
            .extensions
            .get::<AuthContext>()
            .and_then(|context| context.principal.user.as_ref())
            .map(|user| user.id.as_str());
        apply(&state, &name, change, actor).await?;
        "Credential updated successfully"
    } else {
        let store = state
            .store
            .as_ref()
            .ok_or(CredentialError::DbNotConnected)?;
        if !store.delete(&name).await? {
            return Err(CredentialError::CredentialNotFound {
                credential_name: name,
            });
        }
        state.registry.remove_credential(&name);
        "Credential deleted successfully"
    };
    Ok(Json(WriteReply {
        success: true,
        message,
    }))
}

async fn apply(
    state: &CredentialState,
    name: &str,
    change: UpdateCredentialItem,
    actor: Option<&str>,
) -> Result<(), CredentialError> {
    let store = state
        .store
        .as_deref()
        .ok_or(CredentialError::DbNotConnected)?;
    let existing = store
        .find_by_name(name)
        .await?
        .ok_or(CredentialError::CredentialNotFoundInDb)?;
    let patch = resolve(state, change)?;
    let update = CredentialUpdate {
        patch: &patch,
        new_encryption_key: None,
        actor,
    };
    let merged = update_db_credential(store, &state.cipher, &existing, update).await?;
    state
        .registry
        .apply_credential_patch(name, &merged.fields.base.credential_name, &patch);
    Ok(())
}

fn resolve(
    state: &CredentialState,
    request: UpdateCredentialItem,
) -> Result<CredentialItem, CredentialError> {
    let fields = request.fields;
    let values = match fields.model_id.as_deref() {
        None | Some("") => CredentialValues::from(fields.credential_values.unwrap_or_default()),
        Some(id) => {
            state
                .lookup
                .as_ref()
                .ok_or(CredentialError::DeploymentRouterMissing)?
                .deployment_credentials(id)
                .ok_or(CredentialError::ModelNotFound)?
                .credential_values
        }
    };
    Ok(CredentialItem {
        credential_name: fields.credential_name,
        credential_info: fields.credential_info,
        credential_values: values,
    })
}
