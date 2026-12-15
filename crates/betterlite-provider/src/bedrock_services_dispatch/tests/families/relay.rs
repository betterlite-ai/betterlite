#![cfg(test)]
use super::{Interactive, Operation, Output, Probe, fixture, invoke, only};
use crate::bedrock_interactive_dispatch::passthrough;
use betterlite_bedrock::passthrough::{
    BedrockPassthroughPlan, CollectorClock, PassthroughIdentity,
    collector::StreamLogAssembler,
    reply::{NativeReplyRequest, NativeReplyTransform},
    url::PassthroughEnvironment,
};
use betterlite_context::chat_config_selection::{selection::ChatConfigError, tags::ChatConfigTag};
use betterlite_models::{decisions::Json, identity::provider_id::ProviderId};
use betterlite_openai::{
    error::ProviderError,
    openai_base_config::{Headers, Object},
    passthrough::transformation::types::{
        PassthroughLogging, PassthroughSigning, PassthroughTarget, PassthroughUrlRequest,
        RelayCallType,
    },
};
use betterlite_streaming::{
    stream_base_assembly::provider_metadata::ChatConfigSelection,
    stream_chunk_shaping::{creation::StreamInstant, records::StreamChunk},
};
use http::Method;
use std::time::{Duration, UNIX_EPOCH};
use uuid::Uuid;

struct Log;
impl ChatConfigSelection for Log {
    fn select_chat_config(
        &self,
        _model: &str,
        _provider: ProviderId,
    ) -> Result<Option<ChatConfigTag>, ChatConfigError> {
        Ok(Some(ChatConfigTag::Anthropic))
    }
}
impl PassthroughLogging for Log {
    fn set_call_type(&mut self, _kind: RelayCallType) {}
}
impl NativeReplyTransform for Log {
    fn transform(&self, _reply: &NativeReplyRequest<'_>) -> Result<Json, Box<ProviderError>> {
        Ok(Json::Null)
    }
}
impl StreamLogAssembler for Log {
    fn assemble(
        &self,
        _chunks: &[StreamChunk],
        _logging: &mut dyn PassthroughLogging,
    ) -> Option<Json> {
        None
    }
}

pub(super) async fn send() {
    let transport = fixture(200, "{}");
    let fields: Object = serde_json::from_str(r#"{"aws_region_name":"us-east-1"}"#).unwrap();
    let target = PassthroughTarget {
        model: "anthropic.claude-3",
        custom_llm_provider: "bedrock",
        endpoint: "/model/test/invoke",
    };
    let base = "https://bedrock-runtime.us-east-1.amazonaws.com/model/test/invoke";
    let mut log = Log;
    let call = passthrough::Operation {
        plan: plan(),
        url_request: PassthroughUrlRequest {
            api_base: None,
            api_key: None,
            target,
            request_query_params: None,
            litellm_params: &fields,
        },
        signing: PassthroughSigning {
            litellm_params: &fields,
            request_data: None,
            api_base: base,
            model: Some(target.model),
        },
        headers: Headers::new(),
        method: Method::POST,
        deadline: Duration::from_secs(5),
        logging: &mut log,
    };
    let result = invoke(Operation::Passthrough(Box::pin(call.run(&transport))))
        .await
        .unwrap();
    assert!(
        matches!(result,Output::Interactive(value) if matches!(*value,Interactive::Passthrough(_)))
    );
    assert_eq!(only(&transport).url, base);
}

fn plan() -> BedrockPassthroughPlan<'static> {
    let identity = PassthroughIdentity {
        credentials: Some(Probe::identity()),
        bearer_token: None,
        now: UNIX_EPOCH,
    };
    BedrockPassthroughPlan {
        environment: PassthroughEnvironment::default(),
        identity,
        selector: &Log,
        transform: &Log,
        assembler: &Log,
        clock: CollectorClock {
            next_id: Uuid::nil,
            now: || 0,
            instant: || StreamInstant {
                seconds: 0,
                timestamp: Duration::ZERO.as_secs_f64(),
            },
        },
    }
}
