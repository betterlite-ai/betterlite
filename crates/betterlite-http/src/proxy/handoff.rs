use std::fmt::Debug;
use std::sync::Arc;

use http::HeaderMap;
use opentelemetry::Context;
use reqwest::{Body, Method, Request, Url};

use super::ProxiedClient;

// Each exchange gets one notification after the request is built, including a repaired resend but excluding redirect hops.
pub trait Handoff: Debug + Send + Sync {
    fn before_send(&self, method: &Method, path: &str);
}

// A diagnostic belongs to the calling future, even when many calls share this client.
pub trait RequestObserver: Send + Sync {
    fn before_send(&self, url: &Url, headers: &HeaderMap, body: &[u8]);
}

pub(super) fn notify(client: &ProxiedClient, request: &Request) {
    if let Some(observer) = Context::current().get::<Arc<dyn RequestObserver>>()
        && let Some(bytes) = request.body().and_then(Body::as_bytes)
    {
        observer.before_send(request.url(), request.headers(), bytes);
    }
    if let Some(handoff) = &client.handoff {
        handoff.before_send(request.method(), request.url().path());
    }
}
