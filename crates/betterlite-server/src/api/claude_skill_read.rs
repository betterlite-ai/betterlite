mod logging;
mod query;
mod tests;

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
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
use betterlite_core::api::skills::get_delete::call::DEFAULT_SKILLS_PROVIDER;
use betterlite_core::api::skills::get_delete::principal::USER_API_KEY_AUTH;
use betterlite_error::envelope::DetailBody;
use betterlite_models::decisions::Json as Field;
use betterlite_server_base::json_body::decode_body;
use betterlite_server_management::user_activity::query::QueryIssue;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use thiserror::Error;

use self::logging::CallLogging;
use self::query::Parameters;
use crate::api::claude_skill_write::error::WriteError;
use crate::api::claude_skill_write::search::SkillSearch;
use crate::app::inference::skill_calls::{SkillArgs, SkillCalls};
use crate::auth::auth_identity::AuthContext;
use crate::mcp::outbound_credentials::SystemWallClock;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub enum ReadError {
    #[error("invalid skill list parameters")]
    Query(Vec<QueryIssue>),
    #[error(transparent)]
    Skill(#[from] WriteError),
}

impl IntoResponse for ReadError {
    fn into_response(self) -> Response {
        match self {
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
    logging: CallLogging,
    calls: SkillCalls,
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
    calls: SkillCalls,
    search: SkillSearch,
) -> Router {
    let base = Settings::resolve_environment(&ReadEnvironment(state))
        .map(|credentials| credentials.api_base)
        .map_err(Arc::new);
    let reads = Reads {
        limits,
        logging: CallLogging {
            executor: Arc::clone(&state.executor),
            clock: SystemWallClock,
        },
        calls,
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
) -> Result<ClaudeSkillReadInput, WriteError> {
    let size = JsonBoundary {
        known_bytes: bytes.len(),
    };
    limits.check(ApiBoundariesInput::Json(size))?;
    match bytes {
        [] => Ok(ClaudeSkillReadInput::default()),
        _ => Ok(decode_body(bytes)?),
    }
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
) -> Result<Json<ClaudeSkillReadResult>, ReadError> {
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
            return Ok(Json(ClaudeSkillReadResult::List(page.0)));
        }
        Action::List(listing.page)
    };
    let answer = reads
        .execute(request, params.routing, action, &caller)
        .await?;
    Ok(Json(answer))
}

impl Reads {
    async fn execute(
        &self,
        request: Request,
        routing: Routing,
        action: Action,
        caller: &Principal,
    ) -> Result<ClaudeSkillReadResult, WriteError> {
        let (parts, body) = request.into_parts();
        let bytes = to_bytes(body, self.limits.max_json_bytes)
            .await
            .map_err(WriteError::Read)?;
        let mut input = decode_claude_skill_read(&bytes, &self.limits)?;
        resolve(&mut input, routing, &parts.headers);
        match action {
            Action::List(page) => {
                let mut log = self.logging.begin("alist_skills", &input.call.routing)?;
                let args = self.arguments(input.list(page), caller)?;
                let result = self.calls.list(args, &mut log).await?;
                Ok(ClaudeSkillReadResult::List(serde_json::from_value(
                    serde_json::to_value(result)?,
                )?))
            }
            Action::Get(id) => {
                let mut log = self.logging.begin("aget_skill", &input.call.routing)?;
                let args = self.arguments(input.get(id), caller)?;
                let result = self.calls.get(args, &mut log).await?;
                Ok(ClaudeSkillReadResult::Get(serde_json::from_value(
                    serde_json::to_value(result)?,
                )?))
            }
        }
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
        if let Some(forbidden) = ["api_key", "api_base", "user_id"]
            .into_iter()
            .find(|name| fields.contains_key(*name))
        {
            return Err(WriteError::Credential(forbidden));
        }
        let base = self.base.as_ref().map_err(Arc::clone)?;
        fields.insert("api_base".to_owned(), Field::Text(base.clone()));
        if let Some(model) = routing.model {
            fields.insert("model".to_owned(), Field::Text(model));
        }
        if let Some(provider) = routing.custom_llm_provider {
            fields.insert("custom_llm_provider".to_owned(), Field::Text(provider));
        }
        let identity = serde_json::from_value(serde_json::to_value(caller)?)?;
        let mut trusted = SkillArgs::from([(USER_API_KEY_AUTH.to_owned(), identity)]);
        if let Some(raw) = fields.shift_remove("metadata")
            && !matches!(raw, Field::Null)
        {
            let mut requester =
                normalized_metadata_object(MetadataField::Metadata, &raw, self.limits)?;
            requester.retain(|key, _| !key.starts_with("user_api_key_"));
            trusted.insert("requester_metadata".to_owned(), Field::Object(requester));
        }
        fields.insert("metadata".to_owned(), Field::Object(trusted));
        Ok(fields)
    }
}
