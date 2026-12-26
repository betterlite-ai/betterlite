mod capabilities;
mod tests;

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_anthropic::request::BillingHeader;
use betterlite_config::sections::native_messages_hosts_settings::Settings as HostSettings;
use betterlite_core::api::anthropic_beta_filter::Headers;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::messages_host_binding::error::MessagesHostError;
use betterlite_core::messages_host_binding::live::{CallSources, SourcesRequest};
use betterlite_core::messages_host_binding::{
    MessagesHostCall, MessagesHostConfig, MessagesHostReply, MessagesHostSources,
    select_messages_host,
};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use indexmap::IndexMap;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use crate::native_messages_hosts::case_sources;
use capabilities::Plain;

const INIT: &str = r#"{"model":"claude-sonnet-4-5","call_type":"anthropic_messages","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"b8580","function_id":"b8580","litellm_trace_id":"trace-1"}"#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    provider: String,
    model: String,
    messages: Vec<Json>,
    optional_params: IndexMap<String, Json>,
    headers: IndexMap<String, String>,
    api_key: Option<String>,
    api_base: Option<String>,
    global_api_key: Option<String>,
    environment: BTreeMap<String, String>,
    reply: Reply,
    error: Failure,
    stream: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    body: String,
    status: u16,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    message: String,
    status: u16,
}

// the case's call values and what read_sources gave for them over the case environment
struct Fixture {
    hosts: HostSettings,
    read: CallSources,
    explicit: Option<SecretString>,
}

impl Fixture {
    fn sources(&self) -> MessagesHostSources<'_> {
        MessagesHostSources {
            hosts: &self.hosts,
            host: &self.read.host,
            anthropic: &self.read.anthropic,
            eden: &self.read.eden,
            lookup: &self.read.lookup,
        }
    }

    fn call<'call>(&'call self, input: &'call Input) -> MessagesHostCall<'call> {
        MessagesHostCall {
            model: &input.model,
            messages: &input.messages,
            optional_params: &input.optional_params,
            api_base: input.api_base.as_deref(),
            api_key: self.explicit.as_ref(),
            sources: self.sources(),
        }
    }
}

struct Prepared {
    key: Option<SecretString>,
    headers: Headers,
    api_base: Option<String>,
    url: String,
    body: Object,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        select_messages_host(&input.provider).map_or_else(
            || Ok(json!({ "config": null })),
            |config| answer(&config, input),
        )
    }
}

fn answer(config: &MessagesHostConfig, input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .build()
        .map_err(|source| invalid(source.to_string()))?;
    let fixture = runtime
        .block_on(fixture(config, input))
        .map_err(|error| invalid(error.to_string()))?;
    let prepared = prepared_steps(&runtime, config, &fixture, input)?;
    let (reply, cost) = decoded_reply(config, input)?;
    let exception = config.error_class(&input.error.message, input.error.status);
    Ok(json!({
        "config": config.class_name(),
        "provider": config.provider().to_string(),
        "key": prepared.key.as_ref().map(ExposeSecret::expose_secret),
        "url": prepared.url,
        "headers": prepared.headers,
        "api_base": prepared.api_base,
        "body": prepared.body,
        "reply": reply,
        "cost": cost,
        "filters_beta": config.filters_beta_headers(),
        "strips_billing": matches!(config.billing_header(), BillingHeader::Strip),
        "error_class": exception.class_name,
        "error_status": exception.status_code,
    }))
}

fn prepared_steps(
    runtime: &Runtime,
    config: &MessagesHostConfig,
    fixture: &Fixture,
    input: &Input,
) -> Result<Prepared, Box<HelperError>> {
    let call = fixture.call(input);
    let key = config.api_key(&call).map_err(|error| failure(&error))?;
    let validated = config
        .validate_environment(&call, input.headers.clone())
        .map_err(|error| failure(&error))?;
    let url = config
        .complete_url(&call, validated.api_base.as_deref())
        .map_err(|error| failure(&error))?;
    let mut capabilities = Plain;
    let body = runtime
        .block_on(config.transform_request(&mut capabilities, &call))
        .map_err(|error| failure(&error))?;
    Ok(Prepared {
        key,
        headers: validated.headers,
        api_base: validated.api_base,
        url,
        body,
    })
}

fn decoded_reply(
    config: &MessagesHostConfig,
    input: &Input,
) -> Result<(Option<Value>, Option<Value>), Box<HelperError>> {
    if input.stream {
        return Ok((None, None));
    }
    let mut state = logging_state()?;
    let record = config
        .transform_response(MessagesHostReply {
            body: input.reply.body.as_bytes(),
            status: input.reply.status,
            limits: &ApiLimits::default(),
            state: &mut state,
        })
        .map_err(|error| failure(&error))?;
    let reply = serde_json::to_value(&record).map_err(|error| invalid(error.to_string()))?;
    let cost = state
        .model_call_details
        .get("response_cost")
        .map(|value| serde_json::to_value(value).map_err(|error| invalid(error.to_string())))
        .transpose()?;
    Ok((Some(reply), cost))
}

// the call's sources as the gateway reads them per call, over the case environment
async fn fixture(config: &MessagesHostConfig, input: &Input) -> Result<Fixture, SecretLookupError> {
    let hosts = HostSettings {
        global_api_key: secret(input.global_api_key.as_deref()),
    };
    let explicit = secret(input.api_key.as_deref());
    let request = SourcesRequest {
        api_key: explicit.as_ref(),
        api_base: input.api_base.as_deref(),
        headers: &input.headers,
        global_api_key: hosts.global_api_key.as_ref(),
        use_bearer_for_custom_base: false,
    };
    Ok(Fixture {
        read: case_sources(config, &request, &input.environment).await?,
        hosts,
        explicit,
    })
}

fn logging_state() -> Result<LoggingState, Box<HelperError>> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_value_error()?;
    let init = serde_json::from_str::<LoggingInit>(INIT).or_value_error()?;
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        &redactor,
        || String::from("trace"),
        Duration::default,
    )
    .or_value_error()
}

fn secret(value: Option<&str>) -> Option<SecretString> {
    value
        .filter(|text| !text.is_empty())
        .map(|text| SecretString::from(text.to_owned()))
}

fn failure(error: &MessagesHostError) -> Box<HelperError> {
    Box::new(HelperError {
        class: error.class_name().to_owned(),
        status: error.status_code(),
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

fn invalid(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("InvalidInput"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
