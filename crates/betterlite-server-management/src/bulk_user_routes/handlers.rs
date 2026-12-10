use std::collections::BTreeSet;
use std::error::Error;
use std::future::Future;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use serde::Serialize;
use tokio_util::task::TaskTracker;

use super::{BulkUsers, Call, Failure};
use crate::list_api::problem::{ManagementProblem, reject_unknown_query_params};
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::management_envelopes::{ProblemDetail, ResourceResponse};
use crate::proxy_request_contracts::ContractError;
use crate::user_contracts::bulk_delete::{BulkDeleteUserRequest, UserDeleteResult};
use crate::user_contracts::bulk_new::{BulkNewUserRequest, BulkNewUserResponse};
use crate::user_contracts::decode_bulk_user_request;

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Create,
    Delete,
}

enum Request {
    Create(BulkNewUserRequest),
    Delete(BulkDeleteUserRequest),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Reply {
    Created(BulkNewUserResponse),
    Deleted(ResourceResponse<Vec<UserDeleteResult>>),
}

impl Operation {
    fn prepare(
        self,
        caller: Option<Extension<AuthContext>>,
        body: &[u8],
        uri: &Uri,
    ) -> Result<(UserAPIKeyAuth, Request), Box<Response>> {
        match self {
            Self::Create => prepare(caller, body, BulkNewUserRequest::from_value)
                .map(|(auth, data)| (auth, Request::Create(data))),
            Self::Delete => {
                prepare_delete(caller, body, uri).map(|(auth, data)| (auth, Request::Delete(data)))
            }
        }
    }
}

impl Request {
    fn names(&self) -> (&'static str, &'static str) {
        match self {
            Self::Create(_) => ("bulk_create_users_route", "create"),
            Self::Delete(_) => ("bulk_delete_users_action", "delete"),
        }
    }

    async fn execute<B: BulkUsers>(
        &self,
        backend: &B,
        call: &Call<'_>,
        changed_by: Option<&str>,
    ) -> Result<Reply, Failure<B::Error>> {
        match self {
            Self::Create(data) => backend.create(&data.users, call).await.map(Reply::Created),
            Self::Delete(data) => backend
                .delete(data, call, changed_by)
                .await
                .map(|results| Reply::Deleted(ResourceResponse { data: results })),
        }
    }
}

pub(super) async fn endpoint<B: BulkUsers>(
    State(backend): State<Arc<Option<B>>>,
    caller: Option<Extension<AuthContext>>,
    (uri, headers): (Uri, HeaderMap),
    (Extension(operation), Extension(tasks)): (Extension<Operation>, Extension<TaskTracker>),
    body: Bytes,
) -> Response {
    let (auth, request) = match operation.prepare(caller, &body, &uri) {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    let (name, action) = request.names();
    let changed_by = headers
        .get("litellm-changed-by")
        .and_then(|value| value.to_str().ok());
    managed(name, &auth, async {
        let service = connected(backend.as_ref().as_ref())?;
        let call = Call {
            auth: &auth,
            tasks: &tasks,
        };
        request
            .execute(service, &call, changed_by)
            .await
            .map_err(|error| caught(error, action))
    })
    .await
}

fn prepare_delete(
    caller: Option<Extension<AuthContext>>,
    body: &[u8],
    uri: &Uri,
) -> Result<(UserAPIKeyAuth, BulkDeleteUserRequest), Box<Response>> {
    if caller.is_none() {
        return Err(Box::new(unauthenticated()));
    }
    let names = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .map(|(name, _)| name.into_owned())
        .collect::<Vec<_>>();
    reject_unknown_query_params(&names, &BTreeSet::new())
        .map_err(|problem| Box::new(problem.into_response()))?;
    prepare(caller, body, BulkDeleteUserRequest::from_value)
}

fn prepare<T>(
    caller: Option<Extension<AuthContext>>,
    body: &[u8],
    decode: fn(&JsonValue) -> Result<T, ContractError>,
) -> Result<(UserAPIKeyAuth, T), Box<Response>> {
    let Some(Extension(context)) = caller else {
        return Err(Box::new(unauthenticated()));
    };
    let auth = default_management_auth(context.principal.source_key.0.as_ref())
        .map_err(|error| Box::new(internal("authenticate", &error).into_response()))?;
    let request = decode_bulk_user_request(body, decode).map_err(|error| {
        Box::new(
            ManagementProblem(ProblemDetail {
                r#type: "urn:litellm:error:invalid-request-body".to_owned(),
                title: "Invalid request body".to_owned(),
                status: 422,
                detail: error.to_string(),
                allowed: None,
            })
            .into_response(),
        )
    })?;
    Ok((auth, request))
}

fn connected<B>(backend: Option<&B>) -> Result<&B, ManagementProblem> {
    backend.ok_or_else(|| {
        ManagementProblem(ProblemDetail {
            r#type: "urn:litellm:error:database-not-connected".to_owned(),
            title: "Database not connected".to_owned(),
            status: 503,
            detail: "A connected database is required for bulk user management.".to_owned(),
            allowed: None,
        })
    })
}

fn caught<E: Error>(error: Failure<E>, action: &str) -> ManagementProblem {
    match error {
        Failure::Problem(problem) => problem,
        Failure::Exception(source) => internal(action, &source),
    }
}

fn internal<E: Error>(action: &str, _source: &E) -> ManagementProblem {
    // Driver errors can contain row values, so the route logs its operation without the raw cause.
    tracing::error!(operation = action, "bulk user management failed");
    ManagementProblem(ProblemDetail {
        r#type: "urn:litellm:error:internal-server-error".to_owned(),
        title: "Internal server error".to_owned(),
        status: 500,
        detail: format!("Unable to {action} users."),
        allowed: None,
    })
}

async fn managed<R, F>(name: &str, auth: &UserAPIKeyAuth, handler: F) -> Response
where
    R: Serialize + Send + Sync,
    F: Future<Output = Result<R, ManagementProblem>> + Send,
{
    let settings = Settings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let call = ManagementCall {
        function_name: name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    let deps = no_effect_deps(&settings, &limits, &effects, auth);
    let wrapped = management_endpoint_wrapper(call, deps, async {
        handler.await.map_err(|error| ManagementFailure {
            exception: failure_facts("ManagementProblem", error.0.detail.clone(), None),
            error,
        })
    });
    match Box::pin(wrapped).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => error.into_response(),
    }
}
