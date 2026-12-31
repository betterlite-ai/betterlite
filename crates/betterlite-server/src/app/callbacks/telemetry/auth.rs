use betterlite_logging::otel::plumbing::context::context_slots::RequestTraceContext;
use betterlite_logging::otel::plumbing::context::w3c_propagation::inject_trace_context;
use opentelemetry::trace::SpanContext;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::auth_errors::request_state::RequestTelemetry;
use betterlite_auth::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use betterlite_auth::source_auth::source_identity;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::otel::legacy_lifecycle::lifecycle::LegacyLifecycle;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use betterlite_logging::otel::logger_runtime::{LoggerRuntime, hooks, legacy};
use betterlite_logging::otel::model::baggage::promoted_baggage;
use betterlite_logging::otel::model::metadata::request_identity::from_auth::from_user_api_key_auth;
use betterlite_logging::otel::model::metadata::wire::payload::Auth;
use betterlite_logging::otel::plumbing::context::baggage_context::set_request_baggage;
use betterlite_logging::otel::v2_callback::identity::IdentitySeed;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_logging::otel::v2_callback::phase::PhaseSpan;
use betterlite_logging::otel::v2_callback::proxy;
use betterlite_models::key_digest::{hashing::hash_token, is_valid_sha256_hash};
use chrono::{DateTime, Utc};
use opentelemetry::baggage::BaggageExt as _;
use opentelemetry::trace::{Status, TraceContextExt as _, Tracer as _, TracerProvider as _};
use opentelemetry::{Context, KeyValue};

use tokio::sync::OnceCell;

use crate::state::auth_errors::AuthFailureHook;
use crate::state::{callback_loggers, virtual_key_auth};
use crate::virtual_key_auth::ports::{AuthScopes, IdentitySeal};

#[derive(Default)]
pub(super) struct RequestState {
    pub(super) legacy: OnceCell<LiveSpan>,
    pub(super) observation: OnceCell<super::request::Observation>,
    pub(super) baggage: OnceCell<Vec<KeyValue>>,
}

enum RequestParent {
    Legacy(Arc<LegacyLifecycle>),
    V2(Arc<LoggerRuntime>),
}

pub(crate) fn install(slot: &mut virtual_key_auth::Slot, loggers: &callback_loggers::Slot) {
    let parent = if let Some(legacy) = &loggers.management {
        RequestParent::Legacy(Arc::clone(&legacy.lifecycle))
    } else if let Ok(runtime) = &loggers.runtime
        && runtime.v2_enabled
    {
        let adapter = Arc::new(V2 {
            runtime: Arc::clone(runtime),
            spend: Arc::clone(&slot.scopes),
        });
        slot.scopes = Arc::<V2>::clone(&adapter);
        slot.identity_seal = adapter;
        RequestParent::V2(Arc::clone(runtime))
    } else {
        return;
    };
    slot.telemetry = Some(Arc::new(parent));
}

// ParentOtelSpan::Opaque cannot cross the serde boundary in tenant admission.
fn carrier(trace: &RequestTraceContext, span: &SpanContext) -> ParentOtelSpan {
    let outgoing = inject_trace_context(trace, &BTreeMap::new(), Some(span));
    let fields = outgoing
        .into_iter()
        .map(|(key, value)| (key, JsonData::String(value)))
        .collect();
    ParentOtelSpan::Json(JsonData::Object(fields))
}

impl RequestTelemetry for RequestParent {
    fn start_request_span(
        &self,
        start: DateTime<Utc>,
        headers: &BTreeMap<String, String>,
    ) -> ParentOtelSpan {
        match self {
            Self::Legacy(lifecycle) => {
                let safe = headers
                    .iter()
                    .map(|(key, value)| (key.clone(), Some(value.clone())))
                    .collect();
                let live = legacy::start_proxy_request_span(
                    &lifecycle.tracer,
                    SpanTime::DateTime(start),
                    0,
                    Some(&safe),
                );
                let parent = carrier(&RequestTraceContext::default(), &live.context);
                if let Some(state) = Context::current().get::<Arc<RequestState>>() {
                    lifecycle.live.register(&live);
                    let _retained = state.legacy.set(live);
                }
                parent
            }
            Self::V2(runtime) => {
                let mut trace = runtime.trace.trace_context();
                let current = Context::current();
                let id = current.span().span_context().span_id();
                if let Some(callback) = runtime.registered.registered_v2_logger()
                    && let Some(live) = callback.roots.get(id)
                {
                    proxy::mark_request_root_span(&callback, &live, None, &mut trace);
                }
                carrier(&trace, current.span().span_context())
            }
        }
    }
    fn has_route_setter(&self) -> bool {
        matches!(self, Self::Legacy(_))
    }
    fn set_route_attributes(
        &self,
        _span: &ParentOtelSpan,
        url_path: &str,
        http_route: Option<&str>,
    ) {
        let context = Context::current();
        let live = context
            .get::<Arc<RequestState>>()
            .and_then(|state| state.legacy.get());
        legacy::set_proxy_request_route(live, Some(url_path), http_route);
    }
}

struct V2 {
    runtime: Arc<LoggerRuntime>,
    spend: Arc<dyn AuthScopes>,
}

impl AuthScopes for V2 {
    fn enter(&self) -> Box<dyn Send + '_> {
        let trace = self.runtime.trace.trace_context();
        let phase = self
            .runtime
            .hooks
            .as_ref()
            .and_then(|hooks| hooks.phase_span("auth", &trace))
            .or_else(|| {
                // Langfuse wraps the logger, so only its published tracer is exposed to the auth phase.
                let provider = self
                    .runtime
                    .published
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()?;
                let tracer = provider.tracer("litellm");
                let span = tracer.start_with_context("auth", &trace.resolve_request_span_context());
                Some(PhaseSpan {
                    span: LiveSpan::from(span),
                })
            });
        Box::new((self.spend.enter(), phase))
    }
}

impl IdentitySeal for V2 {
    fn seal(&self, auth: &UserAPIKeyAuth, model: Option<&str>) {
        let Ok(mut projected) = serde_json::to_value(auth).and_then(serde_json::from_value::<Auth>)
        else {
            return;
        };
        // A constructed identity can retain the bearer credential even if it looks like a digest.
        projected.key_hash = if source_identity(auth).via_virtual_key {
            key_identity(auth)
                .token_hash
                .filter(|token| is_valid_sha256_hash(token))
                .map(str::to_owned)
        } else {
            projected
                .key_hash
                .as_deref()
                .filter(|key| !key.is_empty())
                .map(hash_token)
        };
        let seed = IdentitySeed {
            auth: &projected,
            model,
            request_metadata: None,
            ambient_span: None,
        };
        let mut trace = self.runtime.trace.trace_context();
        let sealed = hooks::seed_request_identity(&self.runtime, &seed, &mut trace)
            .unwrap_or_else(|| self.wrapper_identity(&seed));
        if let Some(state) = sealed.get::<Arc<RequestState>>() {
            let bag = sealed
                .baggage()
                .iter()
                .map(|(key, (value, _))| KeyValue::new(key.to_string(), value.to_string()))
                .collect();
            let _saved = state.baggage.set(bag);
        }
    }
}

impl V2 {
    fn wrapper_identity(&self, seed: &IdentitySeed<'_>) -> Context {
        let config = &self.runtime.base;
        let identity = from_user_api_key_auth(seed.auth, seed.request_metadata);
        let bag = promoted_baggage(
            &identity,
            seed.model,
            &config.baggage_promoted_keys,
            &config.baggage_metadata_keys,
            &config.baggage_team_metadata_keys,
        );
        let context = Context::current();
        for (key, value) in &bag {
            context
                .span()
                .set_attribute(KeyValue::new(key.clone(), value.clone()));
        }
        set_request_baggage(&bag, Some(&context))
    }
}

pub(super) struct Failures {
    pub(super) previous: Arc<dyn AuthFailureHook>,
    pub(super) runtime: Arc<LoggerRuntime>,
}

#[async_trait]
impl AuthFailureHook for Failures {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        if let Some(callback) = self.runtime.registered.registered_v2_logger() {
            let failure = failure_facts(
                "AuthenticationError",
                "request rejected".to_owned(),
                call.original.marker_facts().status_code,
            );
            proxy::async_post_call_failure_hook(
                &callback,
                Some(&failure),
                None,
                None,
                &self.runtime.trace.trace_context(),
            );
        } else {
            Context::current()
                .span()
                .set_status(Status::error("request rejected"));
        }
        self.previous.transform(call).await
    }
}
