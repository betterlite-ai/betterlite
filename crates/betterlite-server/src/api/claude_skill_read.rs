mod query;
mod tests;

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::{ConfigError, EnvironmentLookup};
use betterlite_config::sections::anthropic_credentials::Settings;
use betterlite_core::api::api_boundaries::{ApiBoundariesInput, ApiLimits, JsonBoundary};
use betterlite_core::api::claude_skill_read::{
    ClaudeSkillReadInput, ClaudeSkillReadResult, Pagination,
};
use betterlite_core::api::claude_skill_write::{ClaudeSkillWriteInput, Routing, skill_caller};
use betterlite_core::api::request_metadata_safety::metadata::{
    MetadataField, normalized_metadata_object,
};
use betterlite_core::api::skills::get_delete::call::{
    DEFAULT_SKILLS_PROVIDER, LITELLM_PROXY_PROVIDER,
};
use betterlite_core::api::skills::get_delete::principal::USER_API_KEY_AUTH;
use betterlite_error::envelope::DetailBody;
use betterlite_models::decisions::Json as Field;
use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::user_activity::query::QueryIssue;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::Deserializer;
use thiserror::Error;

use self::query::Parameters;
use crate::api::claude_skill_write::error::WriteError;
use crate::api::claude_skill_write::request_key;
use crate::api::claude_skill_write::search::SkillSearch;
use crate::app::inference::skill_calls::SkillArgs;
use crate::app::inference::skill_calls::pipeline::{SkillCall, SkillOperation, SkillProcessor};
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub enum ReadError {
    #[error("invalid skill read JSON")]
    Invalid(#[from] serde_path_to_error::Error<serde_json::Error>),
    #[error("trailing data after the skill request")]
    Trailing(#[from] serde_json::Error),
    #[error("invalid skill list parameters")]
    Query(Vec<QueryIssue>),
    #[error(transparent)]
    Skill(#[from] WriteError),
}

impl IntoResponse for ReadError {
    fn into_response(self) -> Response {
        match self {
            Self::Invalid(error) if error.inner().is_data() => {
                let detail = format!("invalid skill request field {}", error.path());
                (StatusCode::BAD_REQUEST, Json(DetailBody { detail })).into_response()
            }
            Self::Invalid(_) | Self::Trailing(_) => {
                BodyError::value_error(&["body"], "invalid skill request JSON".to_owned())
                    .into_response()
            }
            Self::Query(detail) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(DetailBody { detail }),
            )
                .into_response(),
            Self::Skill(error) => error.into_response(),
        }
    }
}

struct ReadEnvironment<'server>(&'server ServerState);

impl EnvironmentLookup for ReadEnvironment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        if let Some(value) = self.0.config.environment_variables.get(name) {
            return value.as_ref().map(|text| text.expose_secret().to_owned());
        }
        self.0.shared.environment.get(name).cloned()
    }
}

struct Reads {
    limits: ApiLimits,
    processor: SkillProcessor,
    search: SkillSearch,
    base: Result<String, Arc<ConfigError>>,
}

#[derive(Deserialize)]
struct SkillPath {
    skill_id: Option<String>,
}

enum Action {
    Get(String),
    List(Pagination),
}

pub(crate) fn mount(
    state: &ServerState,
    limits: ApiLimits,
    processor: SkillProcessor,
    search: SkillSearch,
) -> Router {
    let base = if state.config.environment_variables.is_empty() {
        Ok(state.config.sections.anthropic_credentials.api_base.clone())
    } else {
        Settings::resolve_environment(&ReadEnvironment(state))
            .map(|credentials| credentials.api_base)
            .map_err(Arc::new)
    };
    let reads = Reads {
        limits,
        processor,
        search,
        base,
    };
    Router::new()
        .route("/v1/skills", get(read))
        .route("/v1/skills/{skill_id}", get(read))
        .with_state(Arc::new(reads))
}

pub fn decode_claude_skill_read(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<ClaudeSkillReadInput, ReadError> {
    let size = JsonBoundary {
        known_bytes: bytes.len(),
    };
    limits
        .check(ApiBoundariesInput::Json(size))
        .map_err(WriteError::from)?;
    if bytes.is_empty() {
        return Ok(ClaudeSkillReadInput::default());
    }
    let mut decoder = Deserializer::from_slice(bytes);
    let input: ClaudeSkillReadInput = serde_path_to_error::deserialize(&mut decoder)?;
    decoder.end()?;
    if input.api_key.is_some() {
        return Err(ReadError::Skill(WriteError::Credential("api_key")));
    }
    if let Some(forbidden) = ["api_base", "user_id"]
        .into_iter()
        .find(|name| input.call.fields.contains_key(*name))
    {
        return Err(ReadError::Skill(WriteError::Credential(forbidden)));
    }
    Ok(input)
}

fn resolve(input: &mut ClaudeSkillReadInput, routing: Routing, headers: &HeaderMap) {
    let model = headers
        .get("x-litellm-model")
        .and_then(|value| value.to_str().ok());
    input.call.resolve(routing, model);
}

async fn read(
    State(reads): State<Arc<Reads>>,
    Path(path): Path<SkillPath>,
    request: Request,
) -> Result<Response, ReadError> {
    let extensions = request.extensions();
    let principal = extensions.get::<AuthContext>().map(|auth| &auth.principal);
    let caller = skill_caller(principal, extensions.get::<UserAPIKeyAuth>())
        .ok_or(WriteError::Unauthenticated)?;
    let mut params = Parameters::decode(request.uri().query().unwrap_or_default());
    let action = if let Some(id) = path.skill_id {
        Action::Get(id)
    } else {
        let listing = params.listing()?;
        // Search is query-only, so even a malformed body cannot change its provider or prevent it.
        if let Some(query) = listing.query {
            let provider = params
                .routing
                .custom_llm_provider
                .as_deref()
                .unwrap_or(DEFAULT_SKILLS_PROVIDER);
            let Json(page) = reads
                .search
                .run(&caller, Some(provider), &query, listing.top_k)
                .await?;
            return Ok(Json(ClaudeSkillReadResult::List(page.0).hosted()).into_response());
        }
        Action::List(listing.page)
    };
    reads
        .execute(request, params.routing, action, &caller)
        .await
}

impl Reads {
    async fn execute(
        &self,
        request: Request,
        routing: Routing,
        action: Action,
        caller: &Principal,
    ) -> Result<Response, ReadError> {
        let (parts, body) = request.into_parts();
        let bytes = to_bytes(body, self.limits.max_json_bytes)
            .await
            .map_err(WriteError::Read)?;
        let mut input = decode_claude_skill_read(&bytes, &self.limits)?;
        resolve(&mut input, routing, &parts.headers);
        Ok(self.dispatch(input, action, caller, &parts).await?)
    }

    async fn dispatch(
        &self,
        input: ClaudeSkillReadInput,
        action: Action,
        caller: &Principal,
        parts: &Parts,
    ) -> Result<Response, WriteError> {
        let hosted =
            input.call.routing.custom_llm_provider.as_deref() == Some(LITELLM_PROXY_PROVIDER);
        let (operation, data) = match action {
            Action::List(page) => (
                SkillOperation::List,
                self.arguments(input.list(page), caller)?,
            ),
            Action::Get(id) => (SkillOperation::Get, self.arguments(input.get(id), caller)?),
        };
        let key = request_key(&parts.extensions)?;
        let call = SkillCall {
            operation,
            key: &key,
            request: parts,
            data,
            blobs: Vec::new(),
        };
        let (answer, headers) = if operation == SkillOperation::List {
            match self.processor.run(call).await {
                Ok(done) => (ClaudeSkillReadResult::List(done.body), done.headers),
                Err(response) => return Ok(*response),
            }
        } else {
            match self.processor.run(call).await {
                Ok(done) => (ClaudeSkillReadResult::Get(done.body), done.headers),
                Err(response) => return Ok(*response),
            }
        };
        let shown = if hosted { answer.hosted() } else { answer };
        Ok((headers, Json(shown)).into_response())
    }

    fn arguments(
        &self,
        input: ClaudeSkillWriteInput,
        caller: &Principal,
    ) -> Result<SkillArgs, WriteError> {
        let ClaudeSkillWriteInput {
            routing,
            mut fields,
        } = input;
        let base = self.base.as_ref().map_err(Arc::clone)?;
        fields.insert("api_base".to_owned(), Field::Text(base.clone()));
        if let Some(model) = routing.model {
            fields.insert("model".to_owned(), Field::Text(model));
        }
        if let Some(provider) = routing.custom_llm_provider {
            fields.insert("custom_llm_provider".to_owned(), Field::Text(provider));
        }
        let metadata = caller_metadata(caller, fields.shift_remove("metadata"), self.limits)?;
        fields.insert("metadata".to_owned(), metadata);
        Ok(fields)
    }
}

fn caller_metadata(
    caller: &Principal,
    raw: Option<Field>,
    limits: ApiLimits,
) -> Result<Field, WriteError> {
    let identity = serde_json::from_value(serde_json::to_value(caller)?)?;
    let mut trusted = SkillArgs::from([(USER_API_KEY_AUTH.to_owned(), identity)]);
    if let Some(value) = raw.filter(|entry| !matches!(entry, Field::Null)) {
        let mut requester = normalized_metadata_object(MetadataField::Metadata, &value, limits)?;
        requester.retain(|key, _| !key.starts_with("user_api_key_"));
        trusted.insert("requester_metadata".to_owned(), Field::Object(requester));
    }
    Ok(Field::Object(trusted))
}
