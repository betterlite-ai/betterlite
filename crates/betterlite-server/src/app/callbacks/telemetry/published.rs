use crate::state::ServerState;
use betterlite_logging::otel::logger_runtime::types::V2Logger;
use betterlite_logging::otel::v2_callback::registry::CALLBACK_LISTS;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::live::registered_loggers;
use betterlite_logging::registry::sink::CallbackSink;
use indexmap::IndexMap;
use std::borrow::Cow;
use std::sync::{Arc, PoisonError, Weak};
use std::time::SystemTime;

use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_logging::otel::v2_callback::registry::V2Registry;
use opentelemetry::trace::{
    Span, SpanBuilder, SpanContext, SpanKind, Status, Tracer, TracerProvider,
};
use opentelemetry::{Context, InstrumentationScope, KeyValue};
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};

// global::tracer erases the SDK span type. Retain the same server span for the typed auth hooks before it is boxed.
pub(super) struct Published {
    pub(super) provider: SdkTracerProvider,
    pub(super) registry: Weak<V2Registry>,
}

pub(super) struct ProxyTracer {
    tracer: SdkTracer,
    registry: Weak<V2Registry>,
}

impl TracerProvider for Published {
    type Tracer = ProxyTracer;
    fn tracer_with_scope(&self, scope: InstrumentationScope) -> Self::Tracer {
        ProxyTracer {
            tracer: self.provider.tracer_with_scope(scope),
            registry: self.registry.clone(),
        }
    }
}

impl Tracer for ProxyTracer {
    type Span = SharedSpan;

    fn build_with_context(&self, builder: SpanBuilder, parent: &Context) -> Self::Span {
        let server = builder.span_kind == Some(SpanKind::Server);
        let live = LiveSpan::from(self.tracer.build_with_context(builder, parent));
        if server
            && let Some(callback) = self
                .registry
                .upgrade()
                .and_then(|registry| registry.registered_v2_logger())
        {
            callback.roots.register(&live);
        }
        SharedSpan(live)
    }
}

pub(super) struct SharedSpan(LiveSpan);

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
        self.0
            .lock()
            .add_event_with_timestamp(name, time, attributes);
    }
    fn add_link(&mut self, context: SpanContext, attributes: Vec<KeyValue>) {
        self.0.lock().add_link(context, attributes);
    }
    fn end_with_timestamp(&mut self, timestamp: SystemTime) {
        self.0.lock().end_with_timestamp(timestamp);
    }
}

// A named callback may already cover several phases. Include the OTEL_* fallback in the same live lists.
pub(super) fn register(state: &ServerState, selected: &V2Logger) {
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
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
        let mut span = self.0.lock();
        if span.is_recording() {
            span.end();
        }
    }
}
