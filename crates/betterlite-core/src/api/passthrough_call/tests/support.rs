#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;
use betterlite_models::resolution::{ProviderIdentity, ResolutionRequest, ResolvedModel};
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::passthrough::transformation::PassthroughStreamCollector;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughError, PassthroughLogging, PassthroughSigning, PassthroughTarget,
    PassthroughUrlRequest, RelayedResponse,
};
use betterlite_openai::watsonx_auth::environment::WatsonxEnvironment;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use secrecy::SecretString;
use tokio::sync::Mutex;
use url::Url;

use super::super::aws::{AwsFlavor, AwsPassthrough};
use super::super::config::ConfigError;
use super::super::ports::PassthroughPorts;
use super::super::success::PassthroughLog;
use super::super::{PassthroughCallArgs, PassthroughClient};

pub(crate) const MODEL: &str = "my-model";
pub(crate) const ENDPOINT: &str = "chat/completions";
const INIT: &str = r#"{"model":"passthrough","call_type":"passthrough","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#;

// the injected B173 client, with the body cap the call's own client copies from it
pub(crate) fn proxy_client(body_bytes: usize) -> ProxiedClient {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap());
    let mut client = ProxiedClient::outbound(&policy).unwrap();
    client.limits.body_bytes = body_bytes;
    client
}

// the caller-made B247 state the call updates, as the proxy and the router make it
pub(crate) fn logging_state() -> LoggingState {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let init: LoggingInit = serde_json::from_str(INIT).unwrap();
    let mut context = CorrelationContext::default();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &redactor,
        || String::from("generated"),
        Duration::default,
    )
    .unwrap()
}

// the shared log a caller hands the call, without a success handler unless a test adds one
pub(crate) fn logging_log() -> Arc<Mutex<PassthroughLog>> {
    Arc::new(Mutex::new(PassthroughLog {
        state: logging_state(),
        correlation: CorrelationContext::default(),
        success: None,
    }))
}

pub(crate) fn base_args() -> PassthroughCallArgs {
    PassthroughCallArgs {
        method: String::from("POST"),
        endpoint: String::from(ENDPOINT),
        model: String::from(MODEL),
        custom_llm_provider: Some(String::from("vllm")),
        api_base: None,
        api_key: None,
        request_query_params: None,
        request_headers: None,
        content: None,
        data: None,
        files: None,
        json: None,
        params: None,
        cookies: None,
        client: None,
        extra: Object::new(),
    }
}

pub(crate) fn vllm_args(api_base: &str) -> PassthroughCallArgs {
    let mut args = base_args();
    args.api_base = Some(api_base.to_owned());
    args
}

pub(crate) fn mantle_args(api_base: &str) -> PassthroughCallArgs {
    let mut args = base_args();
    args.model = String::from("bedrock_mantle/original");
    args.custom_llm_provider = Some(String::from("bedrock_mantle"));
    args.api_base = Some(api_base.to_owned());
    args
}

pub(crate) fn bedrock_args(api_base: &str) -> PassthroughCallArgs {
    let mut args = base_args();
    args.model = String::from("anthropic.claude");
    args.custom_llm_provider = Some(String::from("bedrock"));
    args.api_base = Some(api_base.to_owned());
    args
}

pub(crate) fn resolved(
    model: &str,
    provider: ProviderId,
    api_base: Option<&str>,
    api_key: Option<&str>,
) -> ResolvedModel {
    ResolvedModel {
        model: model.to_owned(),
        provider: ProviderIdentity::Known(provider),
        api_base: api_base.map(str::to_owned),
        api_key: api_key.map(SecretString::from),
    }
}

pub(crate) fn object(pairs: &[(&str, JsonValue)]) -> Object {
    let mut object = Object::new();
    for (name, value) in pairs {
        object.insert((*name).to_owned(), value.clone());
    }
    object
}

pub(crate) fn empty_environment() -> BTreeMap<String, String> {
    BTreeMap::new()
}

pub(crate) fn test_environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// the Watsonx environment the call reads when nothing but the IAM endpoint is set
pub(crate) fn watsonx_environment(iam_url: &str) -> WatsonxEnvironment {
    WatsonxEnvironment::from_lookup(&test_environment(&[("WATSONX_IAM_URL", iam_url)]))
}

pub(crate) fn client_timeouts() -> PassthroughClient {
    PassthroughClient {
        timeout: Duration::from_secs(30),
        connect_timeout: Duration::from_secs(3),
    }
}

pub(crate) fn header(reply: &super::super::PassthroughReply, name: &str) -> Option<String> {
    let found = reply
        .headers
        .iter()
        .find(|(header, _value)| header.eq_ignore_ascii_case(name));
    found.map(|(_header, value)| value.clone())
}

// The call tests for other providers hand in a port that refuses, so reaching it fails the test
pub(crate) fn failing_aws() -> Arc<dyn AwsPassthrough> {
    Arc::new(FailingAws)
}

// The ports each call test hands in: its AWS port and the bundled vocabulary, which the signing tests never read
pub(crate) fn ports(aws: Arc<dyn AwsPassthrough>) -> PassthroughPorts {
    PassthroughPorts {
        aws,
        counter: CollectedCounter::bundled().expect("the bundled cl100k_base vocabulary loads"),
    }
}

struct FailingAws;

fn refused() -> ConfigError {
    ConfigError::ValueError {
        message: String::from("the fake AWS port answers nothing"),
    }
}

// The collector the fakes answer with: it keeps nothing and logs nothing
pub(crate) struct EmptyCollector;
impl PassthroughStreamCollector for EmptyCollector {
    type Logged = Json;

    fn add(&mut self, _chunk: &[u8]) {}

    fn build_logged_response(
        &self,
        _logging_obj: &mut dyn PassthroughLogging,
    ) -> Result<Option<Json>, PassthroughError> {
        Ok(None)
    }
}
#[async_trait]
impl AwsPassthrough for FailingAws {
    fn mantle_endpoint(
        &self,
        _request: &ResolutionRequest<'_>,
    ) -> Result<MantleEndpoint, ConfigError> {
        Err(refused())
    }

    fn complete_url(
        &self,
        _flavor: AwsFlavor,
        _request: &PassthroughUrlRequest<'_>,
    ) -> Result<(Url, String), ConfigError> {
        Err(refused())
    }

    async fn sign_request(
        &self,
        _flavor: AwsFlavor,
        _headers: Headers,
        _context: &PassthroughSigning<'_>,
    ) -> Result<(Headers, Option<Vec<u8>>), ConfigError> {
        Err(refused())
    }

    fn logged_reply(
        &self,
        _flavor: AwsFlavor,
        _target: &PassthroughTarget<'_>,
        _response: &RelayedResponse<'_>,
        _request_data: &Object,
        _logging_obj: &mut dyn PassthroughLogging,
    ) -> Option<Json> {
        None
    }

    fn stream_collector<'port>(
        &'port self,
        _flavor: AwsFlavor,
        _target: &PassthroughTarget<'_>,
    ) -> Box<dyn PassthroughStreamCollector<Logged = Json> + Send + 'port> {
        Box::new(EmptyCollector)
    }
}
