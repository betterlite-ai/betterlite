use std::fmt::Debug;

use reqwest::{Method, Request};

use super::limits::check_headers;
use super::redirect::RedirectCookies;
use super::routing::Follow;
use super::transport_error::TransportError;
use super::{ProxiedClient, StreamResponse, mock, redirect, stream};

// Each exchange gets one notification after the request is built, including a repaired resend but excluding redirect hops.
pub trait Handoff: Debug + Send + Sync {
    fn before_send(&self, method: &Method, path: &str);
}

impl ProxiedClient {
    pub(super) fn notify_handoff(&self, request: &Request) {
        if let Some(handoff) = &self.handoff {
            handoff.before_send(request.method(), request.url().path());
        }
    }

    pub(super) async fn exchange(
        &self,
        built: Request,
        lease: stream::Lease,
        follow: Follow,
        cookies: Option<RedirectCookies>,
    ) -> Result<StreamResponse, TransportError> {
        self.notify_handoff(&built);
        let response = match (self.network_mock, follow) {
            (true, _) => mock::respond(&built).map_err(TransportError::Mock)?,
            // boxed so the hop state machine does not ride inside every caller's future
            (false, Follow::Redirects) => Box::pin(redirect::follow(self, built, cookies)).await?,
            (false, Follow::Never) => self
                .client
                .execute(built)
                .await
                .map_err(TransportError::sending)?,
        };
        check_headers(response.headers(), self.limits.header_bytes)?;
        Ok(StreamResponse { response, lease })
    }
}
