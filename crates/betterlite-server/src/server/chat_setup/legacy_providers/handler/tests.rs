#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest, EmbeddingVector};
use betterlite_openai::stream::SseParser;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_provider::operation::{ChatCompletion, OperationError, OperationResult};
use betterlite_provider::regional_host_dispatch::gateway::RegionalResult;
use betterlite_server_management::python_hooks::PythonHooks;
use futures_util::StreamExt as _;
use rstest::rstest;
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::{chat, embed};
use crate::routes::chat::call_hooks::tests::posted;
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::tests::executor_and_shared;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::provider_call::CallError;
use crate::state::ServerState;

// replicate has its own LiteLLM arm, so the entry that names it never serves a call
const CONFIG: &str = "model_list:\n  - {model_name: serving, litellm_params: {model: my-llm/my-model, api_base: 'http://handler.invalid/v1', api_key: handler-key, timeout: 7}}\n  - {model_name: built-in, litellm_params: {model: replicate/up}}\nlitellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: b10006_serving.INSTANCE}\n    - {provider: replicate, custom_handler: b10006_serving.plain}\n";

// the real betterlite package needs its compiled _native module, so the tests write the shapes a handler touches
const RESPONSES: &str = r#"class ModelResponse:
    def __init__(self):
        self.model = None
        self.content = None

    def model_dump(self):
        message = {"role": "assistant", "content": self.content}
        choice = {"index": 0, "message": message, "finish_reason": "stop"}
        return {"id": "chatcmpl-b10006", "object": "chat.completion", "created": 1, "model": self.model, "choices": [choice]}


class EmbeddingResponse:
    def __init__(self):
        self.model = None
        self.data = []

    def model_dump(self):
        usage = {"prompt_tokens": 1, "total_tokens": 1}
        return {"object": "list", "data": self.data, "model": self.model, "usage": usage}
"#;

const CUSTOM_LLM: &str = r#"class CustomLLM:
    async def acompletion(self, *args, **kwargs):
        raise NotImplementedError("acompletion")

    async def astreaming(self, *args, **kwargs):
        raise NotImplementedError("astreaming")

    async def aembedding(self, *args, **kwargs):
        raise NotImplementedError("aembedding")
"#;

const SERVING: &str = r#"from betterlite.llms.custom_llm import CustomLLM


def described(kwargs):
    named = [kwargs["model"], str(kwargs["api_key"]), str(kwargs["api_base"]), str(kwargs["timeout"])]
    return "|".join([*named, ",".join(sorted(kwargs))])


def piece(text, finished):
    reason = "stop" if finished else ""
    return {"text": text, "is_finished": finished, "finish_reason": reason, "index": 0, "tool_use": None, "usage": None}


class Plain:
    async def acompletion(self, **kwargs):
        kwargs["print_verbose"]("acompletion")
        response = kwargs["model_response"]
        response.content = described(kwargs)
        return response

    async def astreaming(self, **kwargs):
        yield piece(kwargs["model"], False)
        yield piece(described(kwargs), False)
        yield piece("", True)

    async def aembedding(self, **kwargs):
        response = kwargs["model_response"]
        response.data = [{"object": "embedding", "index": 0, "embedding": described(kwargs)}]
        return response


class Subclassed(Plain, CustomLLM):
    pass


class Refused(Exception):
    status_code = 429


class Failing:
    async def acompletion(self, **kwargs):
        raise Refused("slow down")


plain = Plain()
subclassed = Subclassed()
failing = Failing()
"#;

const CHAT_KEYWORDS: &str = "my-model|handler-key|http://handler.invalid/v1|7.0|acompletion,api_base,api_key,client,custom_prompt_dict,encoding,headers,litellm_params,logger_fn,logging_obj,messages,model,model_response,optional_params,print_verbose,timeout";

const EMBEDDING_KEYWORDS: &str = "my-model|handler-key|http://handler.invalid/v1|7.0|api_base,api_key,input,litellm_params,logging_obj,model,model_response,optional_params,print_verbose,timeout";

const CHAT_BODY: &[u8] = br#"{"model":"serving","messages":[{"role":"user","content":"hi"}]}"#;

const STREAM_BODY: &str =
    r#"{"model":"serving","messages":[{"role":"user","content":"hi"}],"stream":true}"#;

// the handler module and the betterlite shapes sit beside config.yaml, whose folder the hooks put on sys.path
async fn workspace(instance: &str) -> (TempDir, Arc<ServerState>) {
    let source = CONFIG.replace("INSTANCE", instance);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir_all(root.join("betterlite/types")).unwrap();
    fs::create_dir_all(root.join("betterlite/llms")).unwrap();
    for package in ["betterlite", "betterlite/types", "betterlite/llms"] {
        fs::write(root.join(package).join("__init__.py"), "").unwrap();
    }
    fs::write(root.join("betterlite/types/utils.py"), RESPONSES).unwrap();
    fs::write(root.join("betterlite/llms/custom_llm.py"), CUSTOM_LLM).unwrap();
    fs::write(root.join("b10006_serving.py"), SERVING).unwrap();
    let config_path = root.join("config.yaml");
    fs::write(&config_path, &source).unwrap();
    let hooks = PythonHooks::new(Some(config_path));
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let (executor, mut shared) = executor_and_shared(&config, environment, None);
    let providers =
        LegacyProviders::load(&config, &executor.deployments, &shared.environment, &hooks)
            .await
            .unwrap();
    shared.python_hooks = Arc::new(hooks);
    shared.legacy_providers = Arc::new(providers);
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    (directory, Arc::new(state))
}

fn missing(provider: &str) -> OperationError {
    OperationError::UnavailableAdapter {
        provider: provider.to_owned(),
    }
}

fn assert_handler_chunks(bytes: &[u8]) {
    let mut parser = SseParser::default();
    let events = parser.push(bytes).unwrap();
    assert!(parser.finish().is_empty());
    let chunks: Vec<Chunk> = events
        .iter()
        .map(|event| serde_json::from_slice(event).unwrap())
        .collect();
    let [first, second, last] = chunks.as_slice() else {
        panic!("expected two content chunks and a finish chunk, got {chunks:?}");
    };
    assert_eq!(first.choices[0].delta.content.as_deref(), Some("my-model"));
    assert_eq!(
        second.choices[0].delta.content.as_deref(),
        Some(CHAT_KEYWORDS)
    );
    assert_eq!(last.choices[0].finish_reason.as_deref(), Some("stop"));
}

// The proxy adds [DONE] after the custom handler's iterator ends.
async fn assert_stream(state: &ServerState) {
    let request = ChatRequest::parse(STREAM_BODY.as_bytes()).unwrap();
    let (result, _, _) = chat(
        Some(&state.shared.legacy_providers),
        missing("my-llm"),
        &state.executor.deployments[0],
        &request,
    )
    .await
    .unwrap();
    let OperationResult::Regional(RegionalResult::Stream(frames)) = result else {
        panic!("astreaming's iterator is the frame stream");
    };
    let bytes = frames.map(Result::unwrap).concat().await;
    assert_handler_chunks(&bytes);

    let app = chat_routes_with_call_id(state.chat_calls().unwrap(), false).unwrap();
    let response = app
        .oneshot(posted("/v1/chat/completions", STREAM_BODY))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let chunks = body
        .strip_suffix(b"data: [DONE]\n\n")
        .expect("the route ends the stream");
    assert_handler_chunks(chunks);
}

#[rstest]
#[case::plain_class("plain")]
#[case::custom_llm_subclass("subclassed")]
#[tokio::test]
async fn a_handler_serves_chat_a_stream_and_an_embedding(#[case] instance: &str) {
    let (directory, state) = workspace(instance).await;
    let providers = Some(&state.shared.legacy_providers);
    let deployment = &state.executor.deployments[0];
    let chat_request = ChatRequest::parse(CHAT_BODY).unwrap();
    let (chat_result, _, _) = chat(providers, missing("my-llm"), deployment, &chat_request)
        .await
        .unwrap();
    let OperationResult::Chat(ChatCompletion::OpenAi(completion)) = chat_result else {
        panic!("a handler's ModelResponse is the chat completion");
    };
    assert_eq!(completion.model, "serving");
    assert_eq!(
        completion.choices[0].message.content.as_deref(),
        Some(CHAT_KEYWORDS)
    );
    assert_stream(&state).await;
    let embedding_request =
        EmbeddingRequest::parse(br#"{"model":"serving","input":"hi"}"#).unwrap();
    let inputs = state.embedding_runtimes().inputs(deployment);
    let (answer, _, _) = embed(providers, missing("my-llm"), inputs, &embedding_request)
        .await
        .unwrap();
    assert_eq!(answer.model, "serving");
    assert_eq!(
        answer.data[0].embedding,
        EmbeddingVector::Base64(EMBEDDING_KEYWORDS.to_owned())
    );
    state.shared.python_hooks.shutdown().await;
    drop(directory);
}

#[tokio::test]
async fn a_provider_without_a_handler_answers_the_unknown_provider_400() {
    let (directory, state) = workspace("plain").await;
    let providers = Some(&state.shared.legacy_providers);
    let deployment = &state.executor.deployments[0];
    let request = ChatRequest::parse(CHAT_BODY).unwrap();
    let unknown_chat = chat(providers, missing("ghost-llm"), deployment, &request).await;
    assert!(matches!(
        unknown_chat,
        Err(CallError::Route(ChatError::UnknownProvider { provider })) if provider == "ghost-llm"
    ));
    let embedding = EmbeddingRequest::parse(br#"{"model":"serving","input":"hi"}"#).unwrap();
    let inputs = state.embedding_runtimes().inputs(deployment);
    let unknown_embedding = embed(providers, missing("ghost-llm"), inputs, &embedding).await;
    assert!(matches!(
        unknown_embedding,
        Err(CallError::Route(EmbeddingError::UnknownProvider { provider })) if provider == "ghost-llm"
    ));
    let built_in = chat(
        providers,
        missing("replicate"),
        &state.executor.deployments[1],
        &request,
    )
    .await;
    assert!(matches!(
        built_in,
        Err(CallError::Route(ChatError::UnsupportedProvider { model })) if model == "replicate"
    ));
    // a caller with no Shared holds no handlers, so the adapter error stands
    let unshared = chat(None, missing("my-llm"), deployment, &request).await;
    assert!(matches!(
        unshared,
        Err(CallError::Route(ChatError::UnsupportedProvider { .. }))
    ));
    state.shared.python_hooks.shutdown().await;
    drop(directory);
}

#[tokio::test]
async fn a_raised_exception_keeps_its_status_code() {
    let (directory, state) = workspace("failing").await;
    let request = ChatRequest::parse(CHAT_BODY).unwrap();
    let failed = chat(
        Some(&state.shared.legacy_providers),
        missing("my-llm"),
        &state.executor.deployments[0],
        &request,
    )
    .await;
    let Err(CallError::Route(ChatError::Provider { response })) = failed else {
        panic!("a handler's exception goes through the provider error mapping");
    };
    assert_eq!(response.status, 429);
    assert_eq!(response.body, b"slow down");
    state.shared.python_hooks.shutdown().await;
    drop(directory);
}
