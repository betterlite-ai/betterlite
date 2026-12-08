use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_route_patterns::canonical::RequestRouteSource;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_models::model_registration::JsonObject;
use opentelemetry::trace::{Tracer as _, TracerProvider as _};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use serde::Serialize;

use crate::management_effects::data::ManagementData;
use crate::management_effects::wrapper::{ManagementCall, ManagementDeps};
use crate::management_payload::otel_span::{ManagementHttpRequest, ManagementSpanDeps};
use betterlite_server_guardrails::failure_hook::ports::Clock;

use super::FixtureError;
use super::cache::RecordingCache;
use super::clock::ScriptedClock;
use super::journal::{Effect, Journal};
use super::transports::{RecordingAlertTransport, RecordingSpanTransport};

pub struct Harness {
    pub events: Journal<Effect>,
    pub alert: RecordingAlertTransport,
    pub span: RecordingSpanTransport,
    pub cache: RecordingCache,
    pub clock: Arc<ScriptedClock>,
    pub body_settings: RequestBodySettings,
    pub limits: ApiLimits,
    pub default_auth: UserAPIKeyAuth,
}

impl Harness {
    pub fn new() -> Result<Self, FixtureError> {
        let events = Journal::default();
        Ok(Self {
            events: events.clone(),
            alert: RecordingAlertTransport {
                events: events.clone(),
                sent: Journal::default(),
                fails: false,
            },
            span: RecordingSpanTransport {
                events: events.clone(),
                sent: Journal::default(),
                fails: false,
            },
            cache: RecordingCache {
                events,
                deletes: Journal::default(),
                failing: None,
            },
            clock: Arc::new(ScriptedClock::new()?),
            body_settings: RequestBodySettings::default(),
            limits: ApiLimits::default(),
            default_auth: default_auth()?,
        })
    }

    #[must_use]
    pub fn deps(
        &self,
    ) -> ManagementDeps<'_, RecordingAlertTransport, RecordingSpanTransport, RecordingCache> {
        let scripted = Arc::clone(&self.clock);
        let clock: Arc<dyn Clock> = scripted;
        ManagementDeps {
            alert: Some(&self.alert),
            span: ManagementSpanDeps {
                transport: Some(&self.span),
                otel_v2_enabled: false,
                body_settings: &self.body_settings,
                limits: &self.limits,
            },
            cache: &self.cache,
            default_auth: &self.default_auth,
            clock,
        }
    }
}

#[must_use]
pub fn call<'call>(
    data: Option<&'call ManagementData<'call>>,
    auth: Option<&'call UserAPIKeyAuth>,
    parent: Option<&'call LiveSpan>,
) -> ManagementCall<'call> {
    ManagementCall {
        function_name: "generate_key_fn",
        request_kwargs: JsonObject::new(),
        data,
        user_api_key_dict: auth,
        parent_otel_span: parent,
        http_request: None,
    }
}

#[must_use]
pub fn http_request(path: &str) -> ManagementHttpRequest<'_> {
    ManagementHttpRequest {
        route: RequestRouteSource {
            scope: Ok(None),
            url_path: path,
        },
        body: RequestBodyInput {
            method: "POST".to_owned(),
            route_path: path.to_owned(),
            headers: BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]),
            query_params: BTreeMap::new(),
            body: br#"{"key": "sk-created"}"#.to_vec(),
            client_requested_model: None,
            cached_body: None,
            form_fields: None,
        },
    }
}

pub fn default_auth() -> Result<UserAPIKeyAuth, FixtureError> {
    Ok(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))?)
}

pub fn actor_auth() -> Result<UserAPIKeyAuth, FixtureError> {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(
        r#"{"user_id": "u1", "user_role": "proxy_admin", "key_alias": "ops"}"#,
    )?;
    Ok(UserAPIKeyAuth::construct(AuthInput::Dict(fields))?)
}

#[must_use]
pub fn parent_span() -> LiveSpan {
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(InMemorySpanExporter::default())
        .build();
    let tracer = provider.tracer("management-effects");
    LiveSpan::from(tracer.start("parent"))
}

#[must_use]
pub fn exception() -> ExceptionFacts {
    ExceptionFacts {
        class_name: "ProxyException".to_owned(),
        message: Some("boom".to_owned()),
        ..ExceptionFacts::default()
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct CreatedKey {
    pub alias: String,
    pub user_id: String,
}

#[must_use]
pub fn created_key() -> CreatedKey {
    CreatedKey {
        alias: "ops".to_owned(),
        user_id: "u1".to_owned(),
    }
}
