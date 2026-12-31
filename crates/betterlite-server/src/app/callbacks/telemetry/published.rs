use super::boundary::{Boundary, Source};
use super::rejection::Mode;
use super::{LiveSpan, LoggerRuntime};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;
use crate::state::ServerState;
use betterlite_logging::otel::logger_runtime::publish::publish_global_v2_provider;
use betterlite_logging::otel::logger_runtime::types::{CallbackHooks, V2Logger};
use betterlite_logging::otel::v2_callback::registry::{CALLBACK_LISTS, V2Registry};
use betterlite_logging::registry::{
    identity::CallbackIdentity, live::registered_loggers, sink::CallbackSink,
};
use indexmap::IndexMap;
use opentelemetry::trace::{Span, SpanBuilder, SpanContext, SpanKind, Status};
use opentelemetry::trace::{Tracer, TracerProvider};
use opentelemetry::{Context, InstrumentationScope, KeyValue, global};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};
use std::borrow::Cow;
use std::sync::{Arc, PoisonError, Weak};
use std::time::{Duration, SystemTime};

// global::tracer erases the SDK span type. Retain the same server span for the typed auth hooks before it is boxed.
pub(super) struct Published {
    pub(super) provider: SdkTracerProvider,
    pub(super) registry: Weak<V2Registry>,
}
pub(super) struct ProxyTracer(SdkTracer, Weak<V2Registry>);
impl TracerProvider for Published {
    type Tracer = ProxyTracer;
    fn tracer_with_scope(&self, scope: InstrumentationScope) -> Self::Tracer {
        let tracer = self.provider.tracer_with_scope(scope);
        ProxyTracer(tracer, self.registry.clone())
    }
}
impl Tracer for ProxyTracer {
    type Span = SharedSpan;
    fn build_with_context(&self, builder: SpanBuilder, parent: &Context) -> Self::Span {
        let server = builder.span_kind == Some(SpanKind::Server);
        let live = LiveSpan::from(self.0.build_with_context(builder, parent));
        if server
            && let Some(registry) = self.1.upgrade()
            && let Some(callback) = registry.registered_v2_logger()
        {
            callback.roots.register(&live);
        }
        SharedSpan(live)
    }
}
pub(super) struct SharedSpan(pub(super) LiveSpan);
impl Span for SharedSpan {
    fn span_context(&self) -> &SpanContext {
        &self.0.context
    }
    fn is_recording(&self) -> bool {
        self.0.lock().is_recording()
    }
    fn set_attribute(&mut self, attribute: KeyValue) {
        self.0.lock().set_attribute(attribute);
    }
    fn set_status(&mut self, status: Status) {
        self.0.lock().set_status(status);
    }
    fn update_name<T: Into<Cow<'static, str>>>(&mut self, name: T) {
        self.0.lock().update_name(name);
    }
    fn add_event_with_timestamp<T: Into<Cow<'static, str>>>(
        &mut self,
        name: T,
        time: SystemTime,
        attributes: Vec<KeyValue>,
    ) {
        let mut span = self.0.lock();
        span.add_event_with_timestamp(name, time, attributes);
    }
    fn add_link(&mut self, context: SpanContext, attributes: Vec<KeyValue>) {
        self.0.lock().add_link(context, attributes);
    }
    fn end_with_timestamp(&mut self, timestamp: SystemTime) {
        self.0.lock().end_with_timestamp(timestamp);
    }
}

// A named callback may already cover several phases. Include the OTEL_* fallback in the same live lists.
fn register(state: &ServerState, selected: &V2Logger) {
    let shared = &state.shared.callbacks;
    let mut registry = shared.write().unwrap_or_else(PoisonError::into_inner);
    for list in CALLBACK_LISTS {
        if list.phases().iter().all(|phase| {
            registered_loggers(&registry, *phase)
                .iter()
                .any(|entry| Arc::ptr_eq(entry, &selected.callback))
        }) {
            continue;
        }
        let identity = CallbackIdentity {
            class_name: selected.callback.callback_name().to_owned(),
            attributes: IndexMap::new(),
        };
        let sink = CallbackSink::Logger(Arc::clone(&selected.callback));
        let _registration = registry.register(identity, sink, list);
    }
}

// Before the HTTP layer hands ownership to its body, cancellation can drop the last Context.
impl Drop for SharedSpan {
    fn drop(&mut self) {
        self.0.lock().end();
    }
}

pub(crate) async fn stop(state: &ServerState) {
    let slot = &state.callback_loggers;
    let Ok(runtime) = &slot.runtime else { return };
    let handle = &runtime.published;
    let active = handle.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some(provider) = active else { return };
    let timeout = Duration::from_secs(5);
    let tracker = &state.shared.http.tracker;
    let worker = tracker.spawn_blocking(move || provider.shutdown_with_timeout(timeout));
    if let outcome @ (Err(_) | Ok(Err(_))) = worker.await {
        tracing::warn!(?outcome, "OpenTelemetry shutdown did not finish cleanly");
    }
}

pub(super) fn publish(state: &ServerState, runtime: &LoggerRuntime) -> Option<Mode> {
    let loggers = state.callback_loggers.catalog.in_memory_loggers();
    let result = publish_global_v2_provider(runtime, &loggers, &|provider| {
        global::set_text_map_propagator(TraceContextPropagator::new());
        global::set_tracer_provider(Published {
            provider: provider.clone(),
            registry: Arc::downgrade(&runtime.registered),
        });
    });
    let selected = result
        .inspect_err(|error| tracing::debug!(%error, "OTel publication failed"))
        .ok()?;
    register(state, &selected);
    if let Some(hooks) = &selected.hooks {
        let source = Source(Arc::new(Boundary(hooks.clone())));
        add_proxy_callbacks(&state.shared.proxy_logging, Arc::new(source));
    }
    if let Some(CallbackHooks::Generic(callback)) = &selected.hooks {
        runtime.registered.register(callback);
        let configured = &state.config.sections.callback_settings.callbacks;
        let slot = &state.callback_loggers;
        let mut hooks = configured.iter().filter_map(|name| slot.existing(name));
        let post_call = hooks.any(|logger| Arc::ptr_eq(&logger, &selected.callback));
        if !post_call {
            return Some(Mode::Global(Arc::clone(callback)));
        }
    }
    Some(Mode::PostCall)
}
