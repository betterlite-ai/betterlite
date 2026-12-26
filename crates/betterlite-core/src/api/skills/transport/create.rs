use betterlite_anthropic::skills::wire::Skill;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::RequestBody;
use http::Method;
use http::header::{CONTENT_TYPE, HeaderMap};
use uuid::Uuid;

use crate::api::skills::create::handler::{CreateSkillHttpRequest, SkillsCreateHttpHandler};
use crate::api::skills::get_delete::handler::SkillsHandlerError;
use crate::api::skills::transport::{
    Call, SkillFileSource, Transform, answered, multipart, provider_failure,
};

// The create call, holding this call's file source until the assembled body resolves its $file markers.
pub struct CreateTransport {
    client: ProxiedClient,
    source: Box<dyn SkillFileSource>,
}

impl CreateTransport {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10525 builds the shared create transport through this fixed constructor
    pub const fn new(client: ProxiedClient, source: Box<dyn SkillFileSource>) -> Self {
        Self { client, source }
    }
}

impl SkillsCreateHttpHandler for CreateTransport {
    async fn create_skill(
        &self,
        request: CreateSkillHttpRequest<'_>,
    ) -> Result<Skill, SkillsHandlerError> {
        let config = request.config;
        let (headers, body) = create_body(&request, self.source.as_ref())?;
        let call = Call {
            method: Method::POST,
            url: request.url,
            headers,
            query: Vec::new(),
            body,
            config,
            after: request.timeout,
            timeout_status: Some(408_u16),
        };
        answered(&self.client, call, CREATE_SKILL).await
    }
}

const CREATE_SKILL: Transform<Skill> = |config, body| config.transform_create_skill_response(body);

// LiteLLM sends multipart only when files is non-empty, and the body JSON otherwise.
pub(super) fn create_body(
    request: &CreateSkillHttpRequest<'_>,
    source: &dyn SkillFileSource,
) -> Result<(HeaderMap, RequestBody), SkillsHandlerError> {
    let mut headers = request.headers.clone();
    let Some(files) = request
        .body
        .files
        .as_deref()
        .filter(|files| !files.is_empty())
    else {
        let encoded = serde_json::to_vec(request.body).map_err(|error| {
            provider_failure(
                500,
                format!("the request body could not be written: {error}"),
                true,
            )
        })?;
        return Ok((headers, RequestBody::Json(encoded)));
    };
    let resolved = source
        .resolve(request.custom_llm_provider, files)
        .map_err(|error| provider_failure(400, error.to_string(), false))?;
    headers.remove(CONTENT_TYPE);
    let parts = multipart::parts(request.body, resolved);
    let body = RequestBody::Multipart {
        boundary: Uuid::new_v4().to_string(),
        parts,
    };
    Ok((headers, body))
}
