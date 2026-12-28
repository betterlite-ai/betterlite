use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::rejection_provider::{DeploymentSnapshot, SnapshotError};
use betterlite_core::api::batch_output_usage::tokens::BatchTokenCounter as _;
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_rate_limit::token_estimation::services::{InputTokenCounter, TokenCounterRequest};
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{
    Message, NamedToolChoice, TextInput, TokenRequest, ToolChoice, ToolFunctionName,
};

use super::super::ports::inputs::{InputTokenCounterPort, RouterCredentials};
use super::number;

struct CapturedQuery {
    model: String,
    messages: Option<Vec<Json>>,
    text: Option<Json>,
    tools: Option<Vec<Json>>,
    tool_choice: Option<Json>,
}

struct Captured {
    requests: Mutex<Vec<CapturedQuery>>,
    answer: Option<i64>,
}

#[async_trait::async_trait]
impl InputTokenCounter for Captured {
    async fn count_tokens(&self, request: &TokenCounterRequest<'_>) -> Option<i64> {
        let query = CapturedQuery {
            model: request.model.to_owned(),
            messages: request.messages.map(<[Json]>::to_vec),
            text: request.text.cloned(),
            tools: request.tools.map(<[Json]>::to_vec),
            tool_choice: request.tool_choice.cloned(),
        };
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(query);
        self.answer
    }
}

fn captured(answer: Option<i64>) -> (Arc<Captured>, InputTokenCounterPort) {
    let state = Arc::new(Captured {
        requests: Mutex::new(Vec::new()),
        answer,
    });
    let handle = Arc::clone(&state);
    let counter: Arc<dyn InputTokenCounter> = handle;
    (state, InputTokenCounterPort { counter })
}

fn text_request<'request>(
    model: &'request str,
    text: &'request TextInput,
) -> TokenRequest<'request> {
    TokenRequest {
        model,
        custom_tokenizer: None,
        text: Some(text),
        messages: None,
        count_response_tokens: None,
        tools: None,
        tool_choice: None,
    }
}

#[tokio::test]
async fn batch_limiter_token_counter_port_converts_message_fields() {
    let (state, port) = captured(Some(10_i64));
    let raw = r#"{"role":"user","content":"hi","name":"n","tool_call_id":"c","reasoning_content":"r","search_results":{"k":"v"},"extra":7}"#;
    let message: Message = serde_json::from_str(raw).unwrap();
    let messages = vec![message];
    let request = TokenRequest {
        model: "gpt-4o",
        custom_tokenizer: None,
        text: None,
        messages: Some(&messages),
        count_response_tokens: Some(true),
        tools: None,
        tool_choice: None,
    };
    assert_eq!(port.count_tokens(&request).await.unwrap(), 10_usize);
    let queries = state.requests.lock().unwrap();
    assert_eq!(queries.len(), 1_usize);
    let Some(Json::Object(fields)) = queries[0].messages.as_ref().unwrap().first() else {
        panic!("expected an object message");
    };
    assert_eq!(fields.get("role"), Some(&Json::Text("user".to_owned())));
    assert_eq!(fields.get("name"), Some(&Json::Text("n".to_owned())));
    assert_eq!(
        fields.get("tool_call_id"),
        Some(&Json::Text("c".to_owned()))
    );
    assert_eq!(
        fields.get("reasoning_content"),
        Some(&Json::Text("r".to_owned()))
    );
    assert_eq!(fields.get("content"), Some(&Json::Text("hi".to_owned())));
    let results = Json::Object(JsonObject::from([(
        "k".to_owned(),
        Json::Text("v".to_owned()),
    )]));
    assert_eq!(fields.get("search_results"), Some(&results));
    assert_eq!(fields.get("extra"), Some(&number(7_i64)));
    drop(queries);
}

#[tokio::test]
async fn batch_limiter_token_counter_port_converts_content_parts() {
    let (state, port) = captured(Some(4_i64));
    let raw = r#"{"role":"assistant","content":[{"type":"text","text":"hello"},"plain"]}"#;
    let message: Message = serde_json::from_str(raw).unwrap();
    let messages = vec![message];
    let request = TokenRequest {
        model: "m",
        custom_tokenizer: None,
        text: None,
        messages: Some(&messages),
        count_response_tokens: None,
        tools: None,
        tool_choice: None,
    };
    assert_eq!(port.count_tokens(&request).await.unwrap(), 4_usize);
    let queries = state
        .requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(Json::Object(fields)) = queries[0].messages.as_ref().unwrap().first() else {
        panic!("expected an object message");
    };
    let Some(Json::List(parts)) = fields.get("content") else {
        panic!("expected content parts");
    };
    let Json::Object(block) = &parts[0] else {
        panic!("expected a text block");
    };
    assert_eq!(block.get("type"), Some(&Json::Text("text".to_owned())));
    assert_eq!(block.get("text"), Some(&Json::Text("hello".to_owned())));
    assert_eq!(parts[1], Json::Text("plain".to_owned()));
    drop(queries);
}

#[tokio::test]
async fn batch_limiter_token_counter_port_converts_image_part_blocks() {
    let (state, port) = captured(Some(4_i64));
    let raw = r#"{"role":"assistant","content":[{"type":"image_url","image_url":{"url":"u"}}]}"#;
    let message: Message = serde_json::from_str(raw).unwrap();
    let messages = vec![message];
    let request = TokenRequest {
        model: "m",
        custom_tokenizer: None,
        text: None,
        messages: Some(&messages),
        count_response_tokens: None,
        tools: None,
        tool_choice: None,
    };
    assert_eq!(port.count_tokens(&request).await.unwrap(), 4_usize);
    let queries = state
        .requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(Json::Object(fields)) = queries[0].messages.as_ref().unwrap().first() else {
        panic!("expected an object message");
    };
    let Some(Json::List(parts)) = fields.get("content") else {
        panic!("expected content parts");
    };
    let Json::Object(block) = &parts[0] else {
        panic!("expected an image block");
    };
    assert_eq!(block.get("type"), Some(&Json::Text("image_url".to_owned())));
    let Some(Json::Object(data)) = block.get("image_url") else {
        panic!("expected image_url data");
    };
    assert_eq!(data.get("url"), Some(&Json::Text("u".to_owned())));
    drop(queries);
}

#[tokio::test]
async fn batch_limiter_token_counter_port_converts_tool_calls() {
    let (state, port) = captured(Some(4_i64));
    let raw = r#"{"role":"assistant","tool_calls":[{"function":{"arguments":"{\"a\":1}"}}],"function_call":{"arguments":"{\"b\":2}"}}"#;
    let message: Message = serde_json::from_str(raw).unwrap();
    let messages = vec![message];
    let request = TokenRequest {
        model: "m",
        custom_tokenizer: None,
        text: None,
        messages: Some(&messages),
        count_response_tokens: None,
        tools: None,
        tool_choice: None,
    };
    assert_eq!(port.count_tokens(&request).await.unwrap(), 4_usize);
    let queries = state
        .requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(Json::Object(fields)) = queries[0].messages.as_ref().unwrap().first() else {
        panic!("expected an object message");
    };
    let call_arguments = Json::Text(r#"{"a":1}"#.to_owned());
    let call_function = JsonObject::from([("arguments".to_owned(), call_arguments)]);
    let wrapped = Json::Object(call_function);
    let call = Json::Object(JsonObject::from([("function".to_owned(), wrapped)]));
    assert_eq!(fields.get("tool_calls"), Some(&Json::List(vec![call])));
    let function_arguments = Json::Text(r#"{"b":2}"#.to_owned());
    let function = JsonObject::from([("arguments".to_owned(), function_arguments)]);
    assert_eq!(fields.get("function_call"), Some(&Json::Object(function)));
    drop(queries);
}

#[tokio::test]
async fn batch_limiter_token_counter_port_forwards_text_tools_and_choice() {
    let (state, port) = captured(Some(4_i64));
    let one = TextInput::One("hello".to_owned());
    let tools = vec![Json::Object(JsonObject::from([(
        "type".to_owned(),
        Json::Text("function".to_owned()),
    )]))];
    let choice = ToolChoice::Mode("auto".to_owned());
    let mut request = text_request("m", &one);
    request.tools = Some(tools.as_slice());
    request.tool_choice = Some(&choice);
    assert_eq!(port.count_tokens(&request).await.unwrap(), 4_usize);
    let many = TextInput::Many(vec!["a".to_owned(), "b".to_owned()]);
    let second = text_request("m2", &many);
    assert_eq!(port.count_tokens(&second).await.unwrap(), 4_usize);
    let queries = state
        .requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(queries.len(), 2_usize);
    assert_eq!(queries[0].model, "m");
    assert_eq!(queries[0].messages, None);
    assert_eq!(queries[0].text, Some(Json::Text("hello".to_owned())));
    assert_eq!(queries[0].tools, Some(tools));
    assert_eq!(queries[0].tool_choice, Some(Json::Text("auto".to_owned())));
    assert_eq!(queries[1].model, "m2");
    assert_eq!(queries[1].tools, None);
    assert_eq!(queries[1].tool_choice, None);
    assert_eq!(
        queries[1].text,
        Some(Json::List(vec![
            Json::Text("a".to_owned()),
            Json::Text("b".to_owned()),
        ]))
    );
}

#[tokio::test]
async fn batch_limiter_token_counter_port_converts_named_tool_choice() {
    let (state, port) = captured(Some(3_i64));
    let text = TextInput::One("hi".to_owned());
    let choice = ToolChoice::Named(NamedToolChoice {
        function: ToolFunctionName {
            name: "f".to_owned(),
        },
    });
    let mut request = text_request("m", &text);
    request.tool_choice = Some(&choice);
    assert_eq!(port.count_tokens(&request).await.unwrap(), 3_usize);
    let queries = state
        .requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let expected = Json::Object(JsonObject::from([
        ("type".to_owned(), Json::Text("function".to_owned())),
        (
            "function".to_owned(),
            Json::Object(JsonObject::from([(
                "name".to_owned(),
                Json::Text("f".to_owned()),
            )])),
        ),
    ]));
    assert_eq!(queries[0].tool_choice, Some(expected));
}

#[tokio::test]
async fn batch_limiter_token_counter_port_maps_counter_answers() {
    let text = TextInput::One("hi".to_owned());
    let request = text_request("m", &text);
    let (_, missing) = captured(None);
    let error = missing.count_tokens(&request).await.unwrap_err();
    assert!(matches!(error, CountError::MissingInput));
    let (_, negative) = captured(Some(-1_i64));
    let overflow = negative.count_tokens(&request).await.unwrap_err();
    assert!(matches!(overflow, CountError::Overflow));
    let (_, positive) = captured(Some(3_i64));
    assert_eq!(positive.count_tokens(&request).await.unwrap(), 3_usize);
}

enum FakeSnapshot {
    Rows(Arc<[Json]>),
    Absent,
    Broken,
}

impl DeploymentSnapshot for FakeSnapshot {
    fn model_list(&self) -> Result<Option<Arc<[Json]>>, SnapshotError> {
        match self {
            Self::Rows(rows) => Ok(Some(Arc::clone(rows))),
            Self::Absent => Ok(None),
            Self::Broken => Err(SnapshotError::Unreadable),
        }
    }
}

fn json_doc(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn sample_rows() -> Arc<[Json]> {
    Arc::from(vec![
        json_doc(
            r#"{"model_name":"alias","litellm_params":{"model":"azure/gpt-4o","api_base":"https://azure.example","api_key":"secret","organization":"org-1"},"model_info":{"id":"dep-1"}}"#,
        ),
        json_doc(
            r#"{"model_name":"other","litellm_params":{"model":"plain"},"model_info":{"id":"gpt-4o"}}"#,
        ),
        json_doc(r#"{"model_name":"slash","litellm_params":{"model":"/slash"}}"#),
        json_doc(
            r#"{"model_name":"explicit","litellm_params":{"model":"gpt-4o-mini","custom_llm_provider":"vertex_ai","api_key":"k"}}"#,
        ),
        json_doc(r#"{"litellm_params":{"model":123},"model_info":{"id":"no-model"}}"#),
        json_doc("7"),
    ])
}

fn router_credentials(rows: Arc<[Json]>) -> RouterCredentials {
    let source: Arc<dyn DeploymentSnapshot> = Arc::new(FakeSnapshot::Rows(rows));
    RouterCredentials(Some(source))
}

#[test]
fn batch_limiter_router_credentials_prefer_model_ids() {
    let credentials = router_credentials(sample_rows());
    let azure = credentials
        .credentials_with_provider("dep-1", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        azure.get("model"),
        Some(&Json::Text("azure/gpt-4o".to_owned()))
    );
    assert_eq!(
        azure.get("custom_llm_provider"),
        Some(&Json::Text("azure".to_owned()))
    );
    assert_eq!(
        azure.get("api_base"),
        Some(&Json::Text("https://azure.example".to_owned()))
    );
    assert_eq!(azure.get("api_key"), Some(&Json::Text("secret".to_owned())));
    assert_eq!(
        azure.get("organization"),
        Some(&Json::Text("org-1".to_owned()))
    );
    let plain = credentials
        .credentials_with_provider("gpt-4o", None)
        .unwrap()
        .unwrap();
    assert_eq!(plain.get("model"), Some(&Json::Text("plain".to_owned())));
    assert_eq!(
        plain.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
}

#[test]
fn batch_limiter_router_credentials_fall_back_to_model_names() {
    let credentials = router_credentials(sample_rows());
    let alias = credentials
        .credentials_with_provider("alias", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        alias.get("model"),
        Some(&Json::Text("azure/gpt-4o".to_owned()))
    );
    assert_eq!(
        alias.get("custom_llm_provider"),
        Some(&Json::Text("azure".to_owned()))
    );
}

#[test]
fn batch_limiter_router_credentials_infer_provider_from_unprefixed_slash() {
    let credentials = router_credentials(sample_rows());
    let slash = credentials
        .credentials_with_provider("slash", None)
        .unwrap()
        .unwrap();
    assert_eq!(slash.get("model"), Some(&Json::Text("/slash".to_owned())));
    assert_eq!(
        slash.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
    assert_eq!(slash.get("api_base"), Some(&Json::Text(String::new())));
    assert_eq!(slash.get("api_key"), Some(&Json::Null));
}

#[test]
fn batch_limiter_router_credentials_prefer_explicit_provider_and_skip_missing_models() {
    let credentials = router_credentials(sample_rows());
    let explicit = credentials
        .credentials_with_provider("explicit", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        explicit.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai".to_owned()))
    );
    assert_eq!(explicit.get("api_key"), Some(&Json::Text("k".to_owned())));
    assert_eq!(
        credentials
            .credentials_with_provider("no-model", None)
            .unwrap(),
        None
    );
    assert_eq!(
        credentials
            .credentials_with_provider("missing", None)
            .unwrap(),
        None
    );
}

#[test]
fn batch_limiter_router_credentials_production_rows_have_no_credentials() {
    let row = json_doc(r#"{"model_name":"gpt-4o","litellm_params":{"model":"gpt-4o"}}"#);
    let credentials = router_credentials(Arc::from(vec![row]));
    let found = credentials
        .credentials_with_provider("gpt-4o", None)
        .unwrap()
        .unwrap();
    assert_eq!(found.get("model"), Some(&Json::Text("gpt-4o".to_owned())));
    assert_eq!(
        found.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
    assert_eq!(found.get("api_base"), Some(&Json::Text(String::new())));
    assert_eq!(found.get("api_key"), Some(&Json::Null));
    assert_eq!(found.get("organization"), None);
    assert_eq!(
        credentials
            .credentials_with_provider("dep-1", None)
            .unwrap(),
        None
    );
}

#[test]
fn batch_limiter_router_credentials_handle_missing_snapshots() {
    assert_eq!(
        RouterCredentials(None)
            .credentials_with_provider("gpt-4o", None)
            .unwrap(),
        None
    );
    let absent: Arc<dyn DeploymentSnapshot> = Arc::new(FakeSnapshot::Absent);
    assert_eq!(
        RouterCredentials(Some(absent))
            .credentials_with_provider("gpt-4o", None)
            .unwrap(),
        None
    );
    let broken: Arc<dyn DeploymentSnapshot> = Arc::new(FakeSnapshot::Broken);
    assert_eq!(
        RouterCredentials(Some(broken))
            .credentials_with_provider("gpt-4o", None)
            .unwrap(),
        None
    );
}
