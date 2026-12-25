use std::sync::Arc;

use async_trait::async_trait;
use axum::http::Request;
use betterlite_core::agents::json::AgentJson;
use betterlite_models::model_registration::JsonObject;
use betterlite_proxy::agent_endpoints::a2a_stream::error::{StreamError, StreamFailure};
use betterlite_proxy::agent_endpoints::a2a_stream::ports::StreamHooks as _;
use betterlite_redact::secret::Redactor;
use betterlite_server_base::stream_chunks::StreamItem;
use betterlite_server_management::shared_stream::generator::SharedStreamGenerator;
use betterlite_server_management::shared_stream::passthrough::PassThroughHooks;
use betterlite_server_management::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure as GeneratorFailure,
    StreamHooks,
};
use futures_util::StreamExt as _;
use futures_util::stream::iter;
use http::header::HeaderName;
use rstest::rstest;

use super::support::json;
use crate::agent_endpoints::a2a_routes::stream_hooks::A2aStreamHooks;

fn relay<H>(generator: SharedStreamGenerator<(), H>) -> A2aStreamHooks<(), H> {
    A2aStreamHooks {
        generator: Arc::new(generator),
        key: (),
        request_data: JsonObject::new(),
        parts: Request::new(()).into_parts().0,
    }
}

async fn served<H>(
    hooks: &A2aStreamHooks<(), H>,
    events: Vec<Result<AgentJson, StreamError>>,
) -> Vec<Result<AgentJson, StreamFailure>>
where
    H: StreamHooks<()> + 'static,
{
    hooks.serve(iter(events).boxed()).collect().await
}

#[rstest]
#[case::object(r#"{"jsonrpc":"2.0","id":1,"result":{"kind":"task","n":1.5}}"#)]
#[case::text(r#""plain text""#)]
#[case::number("7")]
#[case::list("[1,2]")]
#[case::null("null")]
#[tokio::test]
async fn stream_hooks_pass_each_value_through_unchanged(#[case] text: &str) {
    let passing = relay(SharedStreamGenerator::standalone(None));
    let events = vec![Ok(json(text)), Ok(json(r#""after""#))];
    let out = served(&passing, events).await;
    assert_eq!(out, [Ok(json(text)), Ok(json(r#""after""#))]);
}

#[tokio::test]
async fn stream_hooks_turn_a_failure_into_failed_with_the_redacted_message() {
    let redactor = Redactor::new(16).unwrap();
    let source = HeaderName::from_bytes(b"bad name").unwrap_err();
    let error = StreamError::HeaderName {
        name: "x-trace Traceback (most recent call last): secret".to_owned(),
        source,
    };
    let message = redactor.redact_internal_details(&error.to_string());
    assert_ne!(message, error.to_string());
    let failing = relay(SharedStreamGenerator::standalone(Some(Arc::new(redactor))));
    let out = served(&failing, vec![Ok(json("1")), Err(error), Ok(json("2"))]).await;
    assert_eq!(out, [Ok(json("1")), Err(StreamFailure::Failed { message })]);
}

#[tokio::test]
async fn stream_hooks_turn_an_http_failure_into_rejected() {
    let base = SharedStreamGenerator::<(), PassThroughHooks>::standalone(None);
    let rejecting = relay(SharedStreamGenerator {
        hooks: Arc::new(Rejecting),
        reservation: base.reservation,
        cleanup: base.cleanup,
        cost: None,
        redactor: None,
        limits: base.limits,
        anthropic_ping: base.anthropic_ping,
    });
    let error = StreamError::ReadTimeout { seconds: 5 };
    let out = served(&rejecting, vec![Err(error)]).await;
    let rejected = StreamFailure::Rejected {
        status: 403,
        detail: "blocked by a guardrail".to_owned(),
    };
    assert_eq!(out, [Err(rejected)]);
}

// a failure hook that raises an HTTPException, as a guardrail that blocks the stream does
struct Rejecting;

#[async_trait]
impl StreamHooks<()> for Rejecting {
    fn needs_iterator_wrap(&self) -> bool {
        false
    }

    fn needs_per_chunk_hook(&self) -> bool {
        false
    }

    fn wrap_iterator(
        &self,
        items: ItemStream,
        _key: &(),
        _request_data: &JsonObject,
    ) -> ItemStream {
        items
    }

    async fn chunk_hook(
        &self,
        item: StreamItem,
        _key: &(),
        _request_data: &JsonObject,
        _str_so_far: Option<&str>,
    ) -> Result<StreamItem, GeneratorFailure> {
        Ok(item)
    }

    async fn failure_hook(
        &self,
        _key: &(),
        _failure: &GeneratorFailure,
        _request_data: &JsonObject,
    ) -> Result<(), GeneratorFailure> {
        Err(GeneratorFailure {
            message: "blocked by a guardrail".to_owned(),
            error_type: FailureType::Missing,
            param: FailureParam::Missing,
            status_code: Some(403),
            code: None,
            body: None,
            kind: FailureKind::Http,
        })
    }

    fn fire_deferred_stream_logging(&self, _request_data: &JsonObject) {}
}
