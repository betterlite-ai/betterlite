use super::converse::Identity;
use super::gateway::{provider_error, rejected, unavailable};
use super::request::attempt_settings;
use super::runtime::{call_values, mantle_globals, regions, signing_options, signing_settings};
use super::transform::{Body, Inputs, Payload};
use super::urls;
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::{
    PreparedChat, PreparedHttp,
    body::{convert, header_value},
};
use crate::transform_retry::TransformRetry;
use betterlite_bedrock::claude_platform::resolve_api_key;
use betterlite_bedrock::claude_platform_inputs::body::PlatformWarning;
use betterlite_bedrock::credentials::CredentialSource as _;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_bedrock::mantle_settings::error::MantleSettingsError;
use betterlite_bedrock::openai_invoke::Surface;
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_bedrock::signing::service::{ServiceName, ServiceRequest, sign_service_request};
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_bedrock::{
    converse_call::prepare::CallPlan,
    invoke_primitives::signing::SignRequest,
    mantle_settings::auth as mantle,
    openai_invoke::auth::{self, AwsSigner},
    signing::error::SigningError,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;
use betterlite_models::source::CatalogSnapshot;
use betterlite_openai::chat_choices::endpoint::complete_url;
use futures_util::FutureExt as _;
use http::{HeaderMap, HeaderName, Method};
use std::collections::BTreeMap;
use std::mem::take;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

mod agent;

#[rustfmt::skip]
pub(crate) fn http( signed: AwsSignedRequest, deadline: Duration, ) -> Result<PreparedChat, OperationError> {
    let mut headers = HeaderMap::new();
    for (name, text) in signed.headers {
        let key = HeaderName::try_from(name.as_str()).map_err(rejected)?;
        let mut value = header_value(&text, &name)?;
        value.set_sensitive(true);
        headers.insert(key, value);
    }
    let url = Url::parse(&signed.url).map_err(rejected)?;
    Ok(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: signed.body,
            deadline,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: None,
    })
}

pub(crate) struct Signed {
    pub(crate) request: AwsSignedRequest,
    pub(crate) warnings: Vec<PlatformWarning>,
    pub(crate) fake: bool,
    pub(crate) json_mode: Option<bool>,
    pub(crate) plan: Option<Box<CallPlan>>,
}
pub(crate) async fn request(
    shared: &AnthropicRuntime,
    inputs: &Inputs<'_>,
) -> Result<Signed, OperationError> {
    let snapshot = shared.catalog_store.load();
    SignCall {
        shared,
        inputs,
        snapshot: &snapshot,
    }
    .send()
    .await
}

pub(super) struct SignCall<'call> {
    pub(super) shared: &'call AnthropicRuntime,
    pub(super) inputs: &'call Inputs<'call>,
    pub(super) snapshot: &'call Arc<CatalogSnapshot>,
}

impl SignCall<'_> {
    async fn payload(&self) -> Result<(Payload, Option<String>), OperationError> {
        let call = self.inputs.call;
        let mantle = if call.target.is_none() {
            Some(MantleEndpoint {
                api_base: call.api_base.clone().ok_or_else(unavailable)?,
                api_key: call.api_key.clone(),
                base_model: call.model.clone(),
            })
        } else {
            None
        };
        let url = mantle
            .as_ref()
            .map(|endpoint| complete_url(Some(&endpoint.api_base)));
        let payload = self
            .shared
            .bedrock_payload(self.inputs, self.snapshot, mantle)
            .await?;
        Ok((payload, url))
    }

    async fn agent(
        &self,
        settings: &AwsSettings,
        region_inputs: RegionInputs<'_>,
    ) -> Result<Signed, OperationError> {
        let inputs = self.inputs;
        let credentials = &inputs.runtime.credentials;
        let resolve = |_: &AwsSettings, region: &str| {
            let signing = signing_settings(settings, inputs.deployment);
            credentials.resolve(signing, region.to_owned()).boxed()
        };
        let (request, fake) = agent::sign(inputs, settings, region_inputs, resolve).await?;
        Ok(Signed {
            request,
            warnings: Vec::new(),
            plan: None,
            fake,
            json_mode: None,
        })
    }

    pub(super) async fn send(self) -> Result<Signed, OperationError> {
        let inputs = self.inputs;
        let runtime = inputs.runtime;
        let settings = attempt_settings(runtime, inputs.index, inputs.deployment);
        let settings = settings.ok_or_else(unavailable)?;
        let region_inputs = regions(settings, call_values(runtime, settings, inputs.deployment));
        if matches!(inputs.call.tag, Tag::AgentCore | Tag::InvokeAgent) {
            return self.agent(settings, region_inputs).await;
        }
        let (payload, url) = self.payload().await?;
        let mut body = match payload {
            Payload::Signed(signed) => return Ok(signed),
            Payload::Body(body) => body,
        };
        let warnings = take(&mut body.warnings);
        let (json_mode, fake) = (body.json_mode, body.fake_stream);
        let request = sign(inputs, settings, region_inputs, body, url.as_deref())
            .boxed()
            .await?;
        Ok(Signed {
            request,
            warnings,
            plan: None,
            fake,
            json_mode,
        })
    }
}

#[rustfmt::skip]
async fn sign( inputs: &Inputs<'_>, settings: &AwsSettings, region_inputs: RegionInputs<'_>, payload: Body, mantle_url: Option<&str>, ) -> Result<AwsSignedRequest, OperationError> {
    let call = inputs.call;
    let runtime = inputs.runtime;
    let now = (runtime.sources.now)();
    let options = signing_options(call, settings)?;
    let headers = &pairs(&payload.headers);
    let credentials = &runtime.credentials;
    let resolve = |_: &AwsSettings, region: &str| credentials.resolve(signing_settings(settings, inputs.deployment), region.to_owned()).boxed();
    let api_key = call.api_key.as_ref();
    let model = Some(call.model.as_str());
    let values = call_values(runtime, settings, inputs.deployment);
    let request_data = &payload.data;
    let stream = Some(call.stream.0);
    if let Some(api_base) = mantle_url {
        let mut globals = inputs.deployment.aws_environment.as_ref().map_or_else(|| mantle_globals(&runtime.globals.mantle, region_inputs), MantleGlobals::from);
        if values.bearer.is_some() {
            globals.aws_bearer_token = values.bearer.cloned();
        }
        let request = mantle::SignRequest { headers, optional_params: &convert(options)?, request_data,
            api_base, api_key, model, stream, fake_stream: Some(payload.fake_stream), globals: &globals, now };
        return mantle::sign_request(request, resolve).await.map_err(mantle_failure);
    }
    let url = urls::destination(inputs, values, region_inputs, &options)?;
    if matches!(call.tag, Tag::OpenAi | Tag::RuntimeChatCompletions) {
        let surface = if call.tag == Tag::OpenAi { Surface::Invoke } else { Surface::Runtime };
        let request = SignRequest { headers, optional_params: &options, request_data, api_base: &url,
            api_key, configured_bearer: values.bearer, model, stream, fake_stream: Some(payload.fake_stream), region_inputs, now };
        let signer = AwsSigner { credentials: Identity(credentials, settings, inputs.deployment) };
        return auth::sign_request(surface, request, &signer).await.map_err(auth_failure);
    }
    let platform = call.tag == Tag::ClaudePlatform;
    if platform && resolve_api_key(api_key, inputs.platform).is_some() {
        let mut unsigned = payload.data;
        if payload.fake_stream { unsigned.shift_remove("stream"); }
        return Ok(AwsSignedRequest { method: "POST".to_owned(), url, headers: payload.headers.into_iter().collect(), body: serde_json::to_vec(&unsigned).map_err(rejected)? });
    }
    let service = if platform { ServiceName::AwsExternalAnthropic } else { ServiceName::Bedrock };
    let request = ServiceRequest { service, headers, optional_params: &options.into_iter().collect(), request_data, api_base: &url, model, api_key, configured_bearer: values.bearer, region_inputs, now };
    sign_service_request(request, resolve).await.map_err(signing)
}

pub(super) fn auth_failure(error: auth::AuthError) -> OperationError {
    match error {
        auth::AuthError::Signing(source) => signing(source),
        other @ (auth::AuthError::Region(_) | auth::AuthError::Metadata(_)) => rejected(other),
    }
}

pub(super) fn mantle_failure(error: MantleSettingsError) -> OperationError {
    if let MantleSettingsError::Auth { source } = error {
        return signing(*source);
    }
    if let MantleSettingsError::Signing(source) = error {
        return signing(source);
    }
    rejected(error)
}

pub(super) fn signing(error: SigningError) -> OperationError {
    let status = match &error {
        SigningError::NoCredentials | SigningError::Credential(_) => 401,
        SigningError::MissingRegion => 400,
        SigningError::Auth(_) => return rejected(error),
        SigningError::Endpoint(_)
        | SigningError::SigV4(_)
        | SigningError::Join(_)
        | SigningError::ExecutorClosed => 500,
    };
    provider_error(status, error)
}

fn pairs(headers: &BTreeMap<String, String>) -> Vec<(String, Option<String>)> {
    headers
        .iter()
        .map(|(key, value)| (key.clone(), Some(value.clone())))
        .collect()
}
