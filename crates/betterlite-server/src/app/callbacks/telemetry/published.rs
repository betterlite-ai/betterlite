use super::LiveSpan;
use super::boundary::{Boundary, Source};
use super::rejection::{Failures, Mode};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;
use crate::state::ServerState;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use betterlite_logging::otel::v2_callback::registry::{CALLBACK_LISTS, V2Registry};
use betterlite_logging::registry::{identity::CallbackIdentity, sink::CallbackSink};
use indexmap::IndexMap;
use opentelemetry::global::BoxedTracer;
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
        ProxyTracer(tracer, Weak::clone(&self.registry))
    }
}
impl Tracer for ProxyTracer {
    type Span = SharedSpan;
    fn build_with_context(&self, builder: SpanBuilder, parent_cx: &Context) -> Self::Span {
        let server = builder.span_kind == Some(SpanKind::Server);
        let live = LiveSpan::from(self.0.build_with_context(builder, parent_cx));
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
    fn update_name<T>(&mut self, new_name: T)
    where
        T: Into<Cow<'static, str>>,
    {
        self.0.lock().update_name(new_name);
    }
    fn add_event_with_timestamp<T>(
        &mut self,
        name: T,
        timestamp: SystemTime,
        attributes: Vec<KeyValue>,
    ) where
        T: Into<Cow<'static, str>>,
    {
        let mut span = self.0.lock();
        span.add_event_with_timestamp(name, timestamp, attributes);
    }
    fn add_link(&mut self, span_context: SpanContext, attributes: Vec<KeyValue>) {
        self.0.lock().add_link(span_context, attributes);
    }
    fn end_with_timestamp(&mut self, timestamp: SystemTime) {
        self.0.lock().end_with_timestamp(timestamp);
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

pub(crate) fn server_tracer(runtime: &LoggerRuntime, provider: &SdkTracerProvider) -> BoxedTracer {
    let tracer = provider.tracer("betterlite-server");
    let registered = Arc::downgrade(&runtime.registered);
    BoxedTracer::new(Box::new(ProxyTracer(tracer, registered)))
}

fn publish(
    state: &ServerState,
    runtime: &LoggerRuntime,
) -> Option<(Mode, Arc<dyn CallbackLogger>)> {
    let selected = state.callback_loggers.selected.get()?;
    global::set_text_map_propagator(TraceContextPropagator::new());
    global::set_tracer_provider(Published {
        provider: selected.provider.clone(),
        registry: Arc::downgrade(&runtime.registered),
    });
    // Match register_configured's identity so the selected callback runs once per phase.
    let callbacks = &state.shared.callbacks;
    let mut registry = callbacks.write().unwrap_or_else(PoisonError::into_inner);
    let identity = CallbackIdentity {
        class_name: selected.callback.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    for list in CALLBACK_LISTS {
        let sink = CallbackSink::Logger(Arc::clone(&selected.callback));
        let _registration = registry.register(identity.clone(), sink, list);
    }
    drop(registry);
    if let Some(hooks) = &selected.hooks {
        let source = Source(Arc::new(Boundary(hooks.clone())));
        add_proxy_callbacks(&state.shared.proxy_logging, Arc::new(source));
    }
    let mode = if let Some(CallbackHooks::Generic(callback)) = &selected.hooks {
        runtime.registered.register(callback);
        Mode::Generic(Arc::clone(callback))
    } else {
        Mode::Wrapped
    };
    Some((mode, Arc::clone(&selected.callback)))
}

pub(crate) fn start(state: &ServerState) {
    let slot = &state.callback_loggers;
    let Ok(runtime) = &slot.runtime else { return };
    let selection = if runtime.v2_enabled {
        publish(state, runtime)
    } else {
        slot.management
            .as_ref()
            .zip(slot.existing("otel"))
            .map(|(legacy, logger)| (Mode::Legacy(Arc::clone(legacy)), logger))
    };
    let Some(selected) = selection else { return };
    let (mode, callback) = selected;
    let configured = &state.config.sections.callback_settings.callbacks;
    let mut loggers = configured.iter().filter_map(|name| slot.existing(name));
    let post_call = loggers.any(|logger| Arc::ptr_eq(&logger, &callback));
    let hooks = &state.auth_errors.hook;
    let mut hook = hooks.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(previous) = hook.take() {
        *hook = Some(Arc::new(Failures {
            previous,
            mode,
            post_call,
        }));
    }
}
