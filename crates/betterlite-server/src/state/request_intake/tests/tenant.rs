use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_admission::ports::TenantDestinations as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::request_intake::settings::PlaintextDecryption;
use betterlite_logging::otel::content_projections::StreamOutputAssembler;
use betterlite_logging::otel::fan_out::attach::attach_tenant_fan_out;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_logging::otel::plumbing::exporters::{
    ExporterFactories, ExporterFactory, HttpClients,
};
use betterlite_logging::otel::plumbing::sinks::SpanSink;
use betterlite_logging::otel::proxy_runtime::runtime::{ProxyRuntimeInputs, build_proxy_runtime};
use betterlite_logging::otel::proxy_runtime::slot::request_slot_scope;
use betterlite_logging::otel::proxy_runtime::sources::ProxyTraceSources;
use betterlite_logging::registry::catalog::otel::attributes::AttributeSettings;
use chrono::FixedOffset;
use indexmap::IndexMap;
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::json;

use super::super::tenant::LiveTenantDestinations;
use super::state_with_tenant_host;
use crate::state::ServerState;

#[derive(Debug)]
struct Unused;

#[async_trait]
impl HttpClient for Unused {
    async fn send_bytes(&self, _request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        Err(Box::from("tenant destinations are recorded in memory"))
    }
}

impl StreamOutputAssembler for Unused {
    fn assemble_sse(&self, _frames: &[Vec<u8>]) -> Option<OtelModelValue> {
        None
    }

    fn assemble_chat(
        &self,
        _chunks: &[OtelModelValue],
        _messages: Option<&[OtelModelValue]>,
    ) -> Option<OtelModelValue> {
        None
    }
}

fn runtime(state: &ServerState) -> Arc<LoggerRuntime> {
    let clients = HttpClients {
        traces: Arc::new(Unused),
        metrics: Arc::new(Unused),
        logs: Arc::new(Unused),
    };
    let settings = AttributeSettings::from_settings(&state.config.sections.otel_settings);
    let logger = build_proxy_runtime(ProxyRuntimeInputs {
        config: &state.config,
        environment: Arc::new(state.shared.environment.clone()),
        http_clients: clients.clone(),
        callback_settings: Arc::new(settings),
        configured_exclusions: None,
        assembler: Arc::new(Unused),
        utc_offset: FixedOffset::east_opt(0).unwrap(),
        sources: Arc::new(ProxyTraceSources::new(&state.shared.environment)),
    })
    .unwrap();
    let sink: ExporterFactory =
        Arc::new(|_| Ok(SpanSink::InMemory(InMemorySpanExporter::default())));
    let factories =
        ExporterFactories::new(clients, BTreeMap::from([("otlp_http".to_owned(), sink)]));
    assert!(attach_tenant_fan_out(
        &mut logger.fan_out.lock().unwrap(),
        Arc::new(factories),
        Arc::clone(&logger.scope),
        &[],
        BTreeSet::new(),
    ));
    logger
}

fn key(host: &str) -> UserAPIKeyAuth {
    let body = format!(
        r#"{{
            "api_key": "sk-test",
            "metadata": {{"logging": [{{
                "callback_name": "langfuse_otel",
                "callback_vars": {{
                    "langfuse_public_key": "pk",
                    "langfuse_secret_key": "sk",
                    "langfuse_host": "{host}"
                }}
            }}]}}
        }}"#
    );
    let fields = serde_json::from_str(&body).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

#[tokio::test]
async fn db_override_provider_url_destination_allowed_hosts_seed() {
    let state = state_with_tenant_host();
    let logger = runtime(&state);
    let adapter = LiveTenantDestinations::new(
        &state.config,
        &state.shared,
        Arc::clone(&logger),
        PlaintextDecryption,
    );
    let overrides = &state.shared.config_sync.runtime_overrides;
    let seed = |host| {
        adapter.seed(&key(host), &IndexMap::new()).unwrap();
        logger
            .scope
            .scope()
            .destinations
            .first()
            .map(|destination| destination.as_ref().endpoint.clone())
    };
    let (_, ()) = request_slot_scope(async {
        assert_eq!(
            seed("old.test").as_deref(),
            Some("https://old.test/api/public/otel")
        );
        assert_eq!(seed("new.test"), None);
        overrides
            .set_provider_url_allowed_hosts(json!(["https://NEW.test."]))
            .unwrap();
        assert_eq!(
            seed("new.test").as_deref(),
            Some("https://new.test/api/public/otel")
        );
        assert_eq!(seed("old.test"), None);
        assert_eq!(seed("http://new.test"), None);
        assert_eq!(seed("new.test:8443"), None);
        overrides.set_provider_url_allowed_hosts(json!([])).unwrap();
        assert_eq!(seed("new.test"), None);
    })
    .await;
}
