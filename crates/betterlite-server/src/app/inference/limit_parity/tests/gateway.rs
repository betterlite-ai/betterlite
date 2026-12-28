use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use super::providers::Hold;
use super::{HELLO, PARENT, WAIT};
use crate::app::inference::tests::booted_proxy::{
    Answer, CHAT, POLL, Proxy, Stored, boot, chat, header_text, settles_to, stop,
};

pub(super) struct Gateway {
    pub(super) proxy: Proxy,
    background: usize,
}

impl Gateway {
    pub(super) async fn start(
        config: &str,
        environment: &[(&str, &str)],
        auth: UserAPIKeyAuth,
        provider: Router,
    ) -> Self {
        let startup = Box::pin(boot(config, environment, auth, provider));
        let proxy = timeout(Duration::from_secs(60), startup).await.unwrap();
        // The callback catalog keeps a shutdown waiter alive across requests.
        let background = proxy.state.shared.http.tracker.len();
        Self { proxy, background }
    }

    pub(super) async fn send(&self, body: &str, expected: StatusCode) -> Answer {
        let answer = timeout(WAIT, chat(&self.proxy, body)).await.unwrap();
        assert_eq!(answer.status, expected, "{}", answer.text);
        answer
    }

    pub(super) async fn refused(&self, reason: &str) -> Answer {
        let answer = self.send(HELLO, StatusCode::TOO_MANY_REQUESTS).await;
        assert_eq!(header_text(&answer, "rate_limit_type"), Some(reason));
        answer
    }

    pub(super) async fn hold_parent(&self, hold: &Hold) -> JoinSet<Response> {
        // Give the request a known call id so the child callback can use its live stash.
        let request = Request::post(CHAT)
            .header(header::AUTHORIZATION, "Bearer sk-priority-parity")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-litellm-call-id", PARENT)
            .body(Body::from(HELLO))
            .unwrap();
        let mut pending = JoinSet::new();
        let router = self.proxy.router.clone();
        pending.spawn(async move { router.oneshot(request).await.unwrap() });
        timeout(WAIT, hold.arrived.notified()).await.unwrap();
        pending
    }

    pub(super) async fn drain_requests(&self) {
        let tracker = &self.proxy.state.shared.http.tracker;
        timeout(WAIT, async {
            while tracker.len() > self.background {
                sleep(POLL).await;
            }
        })
        .await
        .unwrap();
    }

    pub(super) async fn check_charge(&self, key: &str, expected: i64) {
        self.drain_requests().await;
        settles_to(&self.proxy, key, Stored::Count(expected)).await;
    }

    pub(super) async fn shutdown(&self) {
        let shared = &self.proxy.state.shared;
        shared.shutdown.start_shutdown();
        shared.http.drain(WAIT).await.unwrap();
        if let Some(set) = shared.proxy_logging.limiter.get() {
            let tasks = &set.limiter.tasks;
            tasks.close();
            timeout(WAIT, tasks.wait()).await.unwrap();
        }
        timeout(WAIT, stop(&self.proxy)).await.unwrap();
    }
}
