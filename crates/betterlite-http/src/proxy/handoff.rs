use std::fmt::Debug;

use reqwest::{Method, Request};

use super::ProxiedClient;

// Each exchange gets one notification after the request is built, including a repaired resend but excluding redirect hops.
pub trait Handoff: Debug + Send + Sync {
    fn before_send(&self, method: &Method, path: &str);
}

pub(super) fn notify(client: &ProxiedClient, request: &Request) {
    if let Some(handoff) = &client.handoff {
        handoff.before_send(request.method(), request.url().path());
    }
}
