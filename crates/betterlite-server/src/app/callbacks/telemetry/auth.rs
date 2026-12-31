use super::published::SharedSpan;
use super::rejection::Rejection;
use betterlite_logging::otel::plumbing::context::context_slots::{
    AnchoredSpan, RequestTraceContext,
};
use betterlite_logging::otel::plumbing::context::w3c_propagation::inject_trace_context;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use super::request::{ATTACHED, Observation, Phase};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_errors::request_state::RequestTelemetry;
use betterlite_auth::master_database_auth::is_master_record;
use betterlite_auth::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use betterlite_auth::source_auth::source_identity;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::otel::legacy_lifecycle::lifecycle::LegacyLifecycle;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use betterlite_logging::otel::logger_runtime::{
    LoggerRuntime, hooks, legacy, publish::fan_out_provider,
};
use betterlite_logging::otel::model::baggage::promoted_baggage;
use betterlite_logging::otel::model::metadata::request_identity::from_auth::from_user_api_key_auth;
use betterlite_logging::otel::model::metadata::wire::payload::Auth;
use betterlite_logging::otel::plumbing::context::baggage_context::set_request_baggage;
use betterlite_logging::otel::proxy_runtime::slot::anchor_request_root;
use betterlite_logging::otel::v2_callback::identity::IdentitySeed;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_logging::otel::v2_callback::phase::PhaseSpan;
use betterlite_models::key_digest::{hashing::hash_token, is_valid_sha256_hash};
use chrono::{DateTime, Utc};
use opentelemetry::trace::{SpanContext, TraceContextExt as _, Tracer as _, TracerProvider as _};
use opentelemetry::{Context, KeyValue};
use tokio::sync::OnceCell;

use crate::state::{callback_loggers, virtual_key_auth};
use crate::virtual_key_auth::ports::{AuthScopes, IdentitySeal};

#[derive(Default)]
pub(super) struct RequestState {
    pub(super) legacy: OnceCell<LiveSpan>,
    pub(super) observation: OnceCell<Observation>,
    pub(super) headers: BTreeMap<&'static str, String>,
    pub(super) route: String,
    pub(super) phase: OnceCell<Weak<PhaseSpan>>,
    pub(super) sealed: OnceCell<Context>,
    pub(super) rejection: OnceCell<Rejection>,
}

impl RequestState {
    pub(super) fn current() -> Option<Arc<Self>> {
        Context::current()
            .get::<Weak<Self>>()
            .and_then(Weak::upgrade)
    }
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
                let at = SpanTime::DateTime(start);
                let live = legacy::start_proxy_request_span(&lifecycle.tracer, at, 0, Some(&safe));
                let parent = carrier(&RequestTraceContext::default(), &live.context);
                if let Some(state) = RequestState::current() {
                    lifecycle.live.register(&live);
                    // The slot follows LoggingState to the tracked completion worker. Its last owner closes an unfinished span.
                    let root = AnchoredSpan {
                        context: live.context.clone(),
                        http_route: None,
                    };
                    let context = Context::current_with_span(SharedSpan(live.clone()));
                    anchor_request_root(root, context.clone());
                    let _saved = state.sealed.set(context);
                    let _retained = state.legacy.set(live);
                }
                parent
            }
            Self::V2(runtime) => carrier(
                &runtime.trace.trace_context(),
                Context::current().span().span_context(),
            ),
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
        let state = RequestState::current();
        let live = state.as_ref().and_then(|active| active.legacy.get());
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
        let Some(state) = RequestState::current() else {
            return self.spend.enter();
        };
        let name = format!("auth {}", state.route);
        let hooks = self.runtime.hooks.as_ref();
        let opened = hooks
            .and_then(|hook| hook.phase_span(&name, &trace))
            .unwrap_or_else(|| {
                // Langfuse wraps the logger, so only its published tracer is exposed to the auth phase.
                let tracer = fan_out_provider(&self.runtime).provider.tracer("litellm");
                let span = tracer.start_with_context(name, &trace.resolve_request_span_context());
                PhaseSpan {
                    span: LiveSpan::from(span),
                }
            });
        let phase = Arc::new(opened);
        let _live = state.phase.set(Arc::downgrade(&phase));
        ATTACHED.set(Some(phase.attach()));
        Box::new((self.spend.enter(), Phase(phase)))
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
                .filter(|token| is_master_record(auth) || is_valid_sha256_hash(token))
                .map(str::to_owned)
        } else {
            let raw = projected.key_hash.as_deref().unwrap_or_default();
            (!raw.is_empty()).then(|| hash_token(raw))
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
        if let Some(state) = RequestState::current() {
            let _saved = state.sealed.set(sealed.clone());
            if let Some(root) = trace.root {
                anchor_request_root(root, sealed.clone());
            }
            ATTACHED.set(Some(sealed.attach()));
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
        let attributes = bag
            .iter()
            .map(|(key, value)| KeyValue::new(key.clone(), value.clone()));
        context.span().set_attributes(attributes);
        set_request_baggage(&bag, Some(&context))
    }
}
