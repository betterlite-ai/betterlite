use std::fmt::Debug;

use reqwest::{Method, Request, Response};

use super::redirect::RedirectCookies;
use super::routing::Follow;
use super::transport_error::TransportError;
use super::{ProxiedClient, mock, redirect};

// Each exchange gets one notification after the request is built, including a repaired resend but excluding redirect hops.
pub trait Handoff: Debug + Send + Sync {
    fn before_send(&self, method: &Method, path: &str);
}

pub(super) fn notify(client: &ProxiedClient, request: &Request) {
    if let Some(handoff) = &client.handoff {
        handoff.before_send(request.method(), request.url().path());
    }
}

pub(super) async fn send(
    client: &ProxiedClient,
    built: Request,
    follow: Follow,
    cookies: Option<RedirectCookies>,
) -> Result<Response, TransportError> {
    notify(client, &built);
    match (client.network_mock, follow) {
        (true, _) => mock::respond(&built).map_err(TransportError::Mock),
        // boxed so the hop state machine does not ride inside every caller's future
        (false, Follow::Redirects) => Box::pin(redirect::follow(client, built, cookies)).await,
        (false, Follow::Never) => client
            .client
            .execute(built)
            .await
            .map_err(TransportError::sending),
    }
}
