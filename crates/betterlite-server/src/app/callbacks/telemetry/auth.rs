use super::request::{ATTACHED, Observation};
use super::{LegacyLifecycle, LiveSpan, LoggerRuntime};
use super::{published::SharedSpan, rejection::Rejection};
use crate::state::{callback_loggers, virtual_key_auth};
use crate::virtual_key_auth::ports::{AuthScopes, IdentitySeal};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_errors::request_state::RequestTelemetry;
use betterlite_auth::master_database_auth::is_master_record;
use betterlite_auth::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use betterlite_auth::source_auth::source_identity;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use betterlite_logging::otel::logger_runtime::{hooks, legacy, publish::fan_out_provider};
use betterlite_logging::otel::model::baggage::promoted_baggage;
use betterlite_logging::otel::model::metadata::request_identity::from_auth::from_user_api_key_auth;
use betterlite_logging::otel::model::metadata::wire::payload::Auth;
use betterlite_logging::otel::plumbing::context::baggage_context::set_request_baggage;
use betterlite_logging::otel::plumbing::context::context_slots::{self, AnchoredSpan};
use betterlite_logging::otel::plumbing::context::w3c_propagation::inject_trace_context;
use betterlite_logging::otel::proxy_runtime::slot::{anchor_request_root, seal_logging_context};
use betterlite_logging::otel::v2_callback::{identity::IdentitySeed, phase::PhaseSpan};
use betterlite_models::key_digest::{hashing::hash_token, is_valid_sha256_hash};
use chrono::{DateTime, Utc};
use opentelemetry::trace::{TraceContextExt as _, Tracer as _, TracerProvider as _};
use opentelemetry::{Context, KeyValue};
use scopeguard::guard;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use tokio::sync::OnceCell;

#[derive(Default)]
pub(super) struct RequestState {
    pub(super) legacy: OnceCell<LiveSpan>,
    pub(super) observation: OnceCell<Arc<Observation>>,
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
    } else if let Ok(Some(runtime)) = &loggers.runtime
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
impl RequestTelemetry for RequestParent {
    fn start_request_span(
        &self,
        start: DateTime<Utc>,
        headers: &BTreeMap<String, String>,
    ) -> ParentOtelSpan {
        let trace = match self {
            Self::V2(runtime) => runtime.trace.trace_context(),
            Self::Legacy(lifecycle) => {
                let safe = headers
                    .iter()
                    .map(|(key, value)| (key.clone(), Some(value.clone())))
                    .collect();
                let at = SpanTime::DateTime(start);
                let live = legacy::start_proxy_request_span(&lifecycle.tracer, at, 0, Some(&safe));
                let root = AnchoredSpan {
                    context: live.context.clone(),
                    http_route: None,
                };
                if let Some(state) = RequestState::current() {
                    lifecycle.live.register(&live);
                    // LoggingState carries the slot to completion. The last context closes an unfinished span.
                    let context = Context::current_with_span(SharedSpan(live.clone()));
                    anchor_request_root(root.clone(), context.clone());
                    let _saved = state.sealed.set(context);
                    let _retained = state.legacy.set(live);
                }
                let mut anchored = context_slots::RequestTraceContext::default();
                anchored.anchor_request_root(root);
                anchored
            }
        };
        // ParentOtelSpan::Opaque cannot cross the serde boundary in tenant admission.
        let fields = inject_trace_context(&trace, &BTreeMap::new(), None)
            .into_iter()
            .map(|(key, value)| (key, JsonData::String(value)))
            .collect();
        ParentOtelSpan::Json(JsonData::Object(fields))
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
        if let Some(state) = RequestState::current() {
            legacy::set_proxy_request_route(state.legacy.get(), Some(url_path), http_route);
        }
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
        let opened = hooks.and_then(|hook| hook.phase_span(&name, &trace));
        let phase = Arc::new(opened.unwrap_or_else(|| {
            // Langfuse exposes its published tracer without the generic phase hook.
            let tracer = fan_out_provider(&self.runtime).provider.tracer("litellm");
            let parent = trace.resolve_request_span_context();
            let span = LiveSpan::from(tracer.start_with_context(name, &parent));
            PhaseSpan { span }
        }));
        let _live = state.phase.set(Arc::downgrade(&phase));
        ATTACHED.set(Some(phase.attach()));
        let restore = guard(phase, |completed| {
            if Context::current().span().span_context() == &completed.span.context {
                ATTACHED.set(None);
            }
        });
        Box::new((self.spend.enter(), restore))
    }
}
impl IdentitySeal for V2 {
    fn seal(&self, auth: &UserAPIKeyAuth, model: Option<&str>) {
        let Ok(mut projected) = transcode::<_, Auth>(auth) else {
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
            seal_logging_context(sealed.clone());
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
        let span = context.span();
        for (key, value) in &bag {
            span.set_attribute(KeyValue::new(key.clone(), value.clone()));
        }
        set_request_baggage(&bag, Some(&context))
    }
}
