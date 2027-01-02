pub mod error;
mod form;
pub mod search;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Bytes, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, Uri, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{delete, post};
use axum::{Json, Router};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::{ConfigError, EnvironmentLookup};
use betterlite_config::sections::anthropic_credentials::Settings as AnthropicSettings;
use betterlite_core::api::api_boundaries::{ApiBoundariesInput, ApiLimits, JsonBoundary};
use betterlite_core::api::claude_skill_write::{
    ClaudeSkillWriteInput, ClaudeSkillWriteResult, Routing, skill_caller,
};
use betterlite_core::api::request_metadata_safety::metadata::{
    MetadataField, normalized_metadata_object,
};
use betterlite_core::api::skills::get_delete::principal::USER_API_KEY_AUTH;
use betterlite_models::decisions::Json as Field;
use betterlite_server_base::json_body::decode_body;
use form_urlencoded::parse;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use self::error::WriteError;
use crate::app::inference::skill_calls::pipeline::{SkillCall, SkillOperation, SkillProcessor};
use crate::app::inference::skill_calls::{Blobs, SkillArgs};
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;

struct SkillEnvironment<'state>(&'state ServerState);

impl EnvironmentLookup for SkillEnvironment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0.config.environment_variables.get(name).map_or_else(
            || self.0.shared.environment.get(name).cloned(),
            |value| {
                value
                    .as_ref()
                    .map(|secret| secret.expose_secret().to_owned())
            },
        )
    }
}

struct Writes {
    processor: SkillProcessor,
    limits: ApiLimits,
    api_base: Result<String, Arc<ConfigError>>,
}

#[derive(Deserialize)]
struct SkillPath {
    skill_id: String,
}

type Answer = Result<Response, WriteError>;

pub(crate) fn mount(state: &Arc<ServerState>, limits: ApiLimits) -> Router {
    let writes = Writes {
        processor: SkillProcessor::new(state),
        api_base: AnthropicSettings::resolve_environment(&SkillEnvironment(state))
            .map(|settings| settings.api_base)
            .map_err(Arc::new),
        limits,
    };
    Router::new()
        .route("/v1/skills", post(create))
        .route("/v1/skills/{skill_id}", delete(remove))
        .with_state(Arc::new(writes))
}

pub fn decode_claude_skill_write(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<ClaudeSkillWriteInput, WriteError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    }))?;
    if bytes.is_empty() {
        return Ok(ClaudeSkillWriteInput::default());
    }
    Ok(decode_body(bytes)?)
}

fn resolve(input: &mut ClaudeSkillWriteInput, uri: &Uri, headers: &HeaderMap) {
    let mut query = Routing::default();
    for (name, value) in parse(uri.query().unwrap_or_default().as_bytes()) {
        match name.as_ref() {
            "model" => query.model = Some(value.into_owned()),
            "custom_llm_provider" => query.custom_llm_provider = Some(value.into_owned()),
            _ => {}
        }
    }
    let model_header = headers
        .get("x-litellm-model")
        .and_then(|value| value.to_str().ok());
    input.resolve(query, model_header);
}

async fn read(
    request: Request,
    limits: ApiLimits,
) -> Result<(Parts, Bytes, Principal), WriteError> {
    let (parts, body) = request.into_parts();
    // With authentication disabled the shared pipeline carries only the internal user key.
    let caller = skill_caller(
        parts
            .extensions
            .get::<AuthContext>()
            .map(|context| &context.principal),
        parts.extensions.get::<UserAPIKeyAuth>(),
    )
    .ok_or(WriteError::Unauthenticated)?;
    let bytes = to_bytes(body, limits.max_json_bytes)
        .await
        .map_err(WriteError::Read)?;
    Ok((parts, bytes, caller))
}

fn arguments(
    input: ClaudeSkillWriteInput,
    caller: &Principal,
    api_base: &str,
    limits: ApiLimits,
) -> Result<SkillArgs, WriteError> {
    let mut fields = input.fields;
    for name in ["api_base", "api_key", "user_id"] {
        if fields.contains_key(name) {
            return Err(WriteError::Credential(name));
        }
    }
    fields.insert("api_base".to_owned(), Field::Text(api_base.to_owned()));
    if let Some(model) = input.routing.model {
        fields.insert("model".to_owned(), Field::Text(model));
    }
    if let Some(provider) = input.routing.custom_llm_provider {
        fields.insert("custom_llm_provider".to_owned(), Field::Text(provider));
    }
    // Only the authenticated principal may establish ownership, including on an otherwise empty DELETE.
    let mut metadata = SkillArgs::new();
    if let Some(raw) = fields.shift_remove("metadata")
        && !matches!(raw, Field::Null)
    {
        let mut requester = normalized_metadata_object(MetadataField::Metadata, &raw, limits)?;
        requester.retain(|name, _| !name.starts_with("user_api_key_"));
        metadata.insert("requester_metadata".to_owned(), Field::Object(requester));
    }
    metadata.insert(
        USER_API_KEY_AUTH.to_owned(),
        serde_json::from_value(serde_json::to_value(caller)?)?,
    );
    fields.insert("metadata".to_owned(), Field::Object(metadata));
    Ok(fields)
}

async fn create(State(writes): State<Arc<Writes>>, request: Request) -> Answer {
    let (parts, bytes, caller) = read(request, writes.limits).await?;
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let (mut input, blobs) = form::decode(&bytes, content_type, &writes.limits)?;
    resolve(&mut input, &parts.uri, &parts.headers);
    let base = writes.api_base.as_deref().map_err(Arc::clone)?;
    let data = arguments(input, &caller, base, writes.limits)?;
    let kind = (SkillOperation::Create, blobs);
    submit(&writes, &parts, data, kind, ClaudeSkillWriteResult::Created).await
}

// base_process_llm_request over the prepared data, answered with the tail's headers
async fn submit<Body>(
    writes: &Writes,
    parts: &Parts,
    data: SkillArgs,
    kind: (SkillOperation, Blobs),
    wrap: fn(Body) -> ClaudeSkillWriteResult,
) -> Answer
where
    Body: DeserializeOwned,
{
    let key = request_key(&parts.extensions)?;
    let (operation, blobs) = kind;
    let call = SkillCall {
        operation,
        key: &key,
        request: parts,
        data,
        blobs,
    };
    Ok(match writes.processor.run(call).await {
        Ok(answer) => (answer.headers, Json(wrap(answer.body))).into_response(),
        Err(response) => *response,
    })
}

// The key the shared pipeline carries; with authentication disabled a request has only its principal, so an empty key stands in
pub(crate) fn request_key(extensions: &Extensions) -> Result<UserAPIKeyAuth, WriteError> {
    if let Some(key) = extensions.get::<UserAPIKeyAuth>() {
        return Ok(key.clone());
    }
    Ok(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))?)
}

async fn remove(
    State(writes): State<Arc<Writes>>,
    Path(path): Path<SkillPath>,
    request: Request,
) -> Answer {
    let (parts, bytes, caller) = read(request, writes.limits).await?;
    let mut input = decode_claude_skill_write(&bytes, &writes.limits)?;
    resolve(&mut input, &parts.uri, &parts.headers);
    let base = writes.api_base.as_deref().map_err(Arc::clone)?;
    let mut data = arguments(input, &caller, base, writes.limits)?;
    data.insert("skill_id".to_owned(), Field::Text(path.skill_id));
    let kind = (SkillOperation::Delete, Blobs::new());
    submit(&writes, &parts, data, kind, ClaudeSkillWriteResult::Deleted).await
}
