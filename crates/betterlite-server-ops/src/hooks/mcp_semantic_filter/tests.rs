#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde_json::json;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::header::truncate_csv_at_name;
use super::{
    ContextWindowError, SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterConfig,
    SemanticToolFilterHook, SemanticToolFilterSettings, SemanticToolIndex,
};

struct FakeIndex {
    query: String,
    kept: Vec<String>,
    failure: Option<SemanticFilterError>,
    indexed: BTreeSet<String>,
    extracted: Mutex<Vec<Vec<JsonValue>>>,
}

#[async_trait]
impl SemanticToolIndex for FakeIndex {
    fn extract_user_query(&self, messages: &[JsonValue]) -> String {
        self.extracted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(messages.to_vec());
        self.query.clone()
    }

    async fn filter_tool_names(
        &self,
        _query: &str,
        _available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError> {
        match &self.failure {
            Some(error) => Err(error.clone()),
            None => Ok(self.kept.clone()),
        }
    }

    async fn indexes_tool(&self, name: &str) -> bool {
        self.indexed.contains(name)
    }

    async fn is_ready(&self) -> bool {
        true
    }
}

struct FakeRuntime {
    index: Arc<FakeIndex>,
    expanded: Vec<JsonValue>,
    build_failure: Option<SemanticFilterError>,
    expand_failure: Option<SemanticFilterError>,
    served: BTreeSet<String>,
    built: Mutex<Vec<SemanticToolFilterSettings>>,
}

impl FakeRuntime {
    fn new(index: Arc<FakeIndex>) -> Self {
        Self {
            index,
            expanded: Vec::new(),
            build_failure: None,
            expand_failure: None,
            served: BTreeSet::new(),
            built: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl SemanticFilterRuntime for FakeRuntime {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        self.built
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(settings.clone());
        match &self.build_failure {
            Some(error) => Err(error.clone()),
            None => {
                let index: Arc<dyn SemanticToolIndex> = Arc::clone(&self.index);
                Ok(index)
            }
        }
    }

    async fn expand_mcp_tools(
        &self,
        _tools: &[JsonValue],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        match &self.expand_failure {
            Some(error) => Err(error.clone()),
            None => Ok(self.expanded.clone()),
        }
    }

    async fn served_mcp_names(&self, _names: BTreeSet<String>) -> BTreeSet<String> {
        self.served.clone()
    }
}

fn index(query: &str, kept: &[&str], indexed: &[&str]) -> FakeIndex {
    FakeIndex {
        query: query.to_owned(),
        kept: kept.iter().map(|name| (*name).to_owned()).collect(),
        failure: None,
        indexed: indexed.iter().map(|name| (*name).to_owned()).collect(),
        extracted: Mutex::new(Vec::new()),
    }
}

fn settings(enabled: bool) -> SemanticToolFilterSettings {
    SemanticToolFilterSettings {
        enabled,
        embedding_model: "text-embedding-3-small".to_owned(),
        top_k: 10_usize,
        similarity_threshold: 0.3_f64,
    }
}

fn hook(index: Arc<FakeIndex>, runtime: Arc<FakeRuntime>) -> SemanticToolFilterHook {
    SemanticToolFilterHook::new(settings(true), index, runtime)
}

fn disabled_hook(index: Arc<FakeIndex>, runtime: Arc<FakeRuntime>) -> SemanticToolFilterHook {
    SemanticToolFilterHook::new(settings(false), index, runtime)
}

fn principal() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("the auth fixture builds")
}

fn data(value: JsonValue) -> JsonMap {
    value
        .as_object()
        .cloned()
        .expect("the test request is a JSON object")
}

fn tools(value: JsonValue) -> Vec<JsonValue> {
    value
        .as_array()
        .cloned()
        .expect("the test tools are a JSON array")
}

fn stat(request: &JsonMap, key: &str) -> Option<String> {
    request
        .get("metadata")
        .and_then(JsonValue::as_object)
        .and_then(|metadata| metadata.get(key))
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

fn dyn_runtime(runtime: &Arc<FakeRuntime>) -> Arc<dyn SemanticFilterRuntime> {
    Arc::clone(runtime)
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).expect("utf-8 log output")
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("poisoned"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

#[tokio::test]
async fn pre_call_skips_call_types_outside_the_three() {
    let index = Arc::new(index("weather", &[], &["weather_tool"]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"type": "mcp", "server_url": "litellm_proxy"}],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Embedding)
        .await
        .expect("the call type is skipped");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_skips_requests_without_tools() {
    let index = Arc::new(index("weather", &[], &[]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("the request is skipped");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_skips_an_empty_tools_array() {
    let index = Arc::new(index("weather", &[], &[]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({"tools": [], "messages": []}));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Completion)
        .await
        .expect("the request is skipped");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_leaves_gateway_references_when_disabled() {
    let index = Arc::new(index("weather", &["weather_tool"], &["weather_tool"]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = disabled_hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"type": "mcp", "server_url": "litellm_proxy"}],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("the filter is disabled");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_keeps_only_the_selected_plain_mcp_tools() {
    let index = Arc::new(index(
        "what is the weather",
        &["weather_tool"],
        &["weather_tool", "search_tool"],
    ));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [
            {"type": "function", "function": {"name": "local_tool"}},
            {"name": "weather_tool", "description": "weather"},
            {"name": "search_tool", "description": "search"}
        ],
        "messages": [{"role": "user", "content": "what is the weather"}]
    }));
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("the tools are filtered");
    assert_eq!(
        request.get("tools"),
        Some(&json!([
            {"type": "function", "function": {"name": "local_tool"}},
            {"name": "weather_tool", "description": "weather"}
        ]))
    );
    assert_eq!(
        stat(&request, "litellm_semantic_filter_stats").as_deref(),
        Some("2->1")
    );
    assert_eq!(
        stat(&request, "litellm_semantic_filter_tools").as_deref(),
        Some("weather_tool")
    );
}

#[tokio::test]
async fn pre_call_keeps_filtering_when_the_metadata_bucket_is_not_an_object() {
    let (logs, _guard) = capture_logs();
    let index = Arc::new(index(
        "what is the weather",
        &["weather_tool"],
        &["weather_tool", "search_tool"],
    ));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"name": "weather_tool"}, {"name": "search_tool"}],
        "messages": [{"role": "user", "content": "what is the weather"}],
        "metadata": "not an object"
    }));
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("the tools are filtered");
    assert_eq!(
        request.get("tools"),
        Some(&json!([{"name": "weather_tool"}]))
    );
    assert_eq!(request.get("metadata"), Some(&json!("not an object")));
    assert!(logs.text().contains(
        "Failed to emit semantic filter metadata: request field metadata is not an object"
    ));
}

#[tokio::test]
async fn pre_call_uses_an_empty_messages_list_as_sent() {
    let index = Arc::new(index("weather", &["weather_tool"], &["weather_tool"]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"name": "weather_tool"}, {"name": "search_tool"}],
        "messages": [],
        "input": [{"role": "user", "content": "weather"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Aresponses)
        .await
        .expect("the empty list is used as sent");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_writes_metadata_under_litellm_metadata_when_present() {
    let index = Arc::new(index("weather", &["weather_tool"], &["weather_tool"]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"name": "weather_tool"}],
        "messages": [{"role": "user", "content": "weather"}],
        "litellm_metadata": {},
        "metadata": {}
    }));
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("the tools are filtered");
    let litellm_metadata = request
        .get("litellm_metadata")
        .and_then(JsonValue::as_object)
        .expect("litellm_metadata is an object");
    assert_eq!(
        litellm_metadata
            .get("litellm_semantic_filter_stats")
            .and_then(JsonValue::as_str),
        Some("1->1")
    );
    assert_eq!(request.get("metadata"), Some(&json!({})));
}

#[tokio::test]
async fn pre_call_reads_the_query_from_responses_input() {
    let index = Arc::new(index("weather", &["weather_tool"], &["weather_tool"]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"name": "weather_tool"}],
        "input": [{"role": "user", "content": "weather"}]
    }));
    hook.pre_call(&principal(), &mut request, CallType::Aresponses)
        .await
        .expect("the tools are filtered");
    let extracted = index
        .extracted
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        extracted,
        vec![tools(json!([{"role": "user", "content": "weather"}]))]
    );
    assert_eq!(
        stat(&request, "litellm_semantic_filter_stats").as_deref(),
        Some("1->1")
    );
}

#[tokio::test]
async fn pre_call_keeps_tools_when_the_query_is_empty() {
    let index = Arc::new(index("", &[], &["weather_tool"]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"name": "weather_tool"}],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("an empty query skips the filter");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_keeps_tools_when_messages_are_absent() {
    let index = Arc::new(index("weather", &[], &["weather_tool"]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({"tools": [{"name": "weather_tool"}]}));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("a request without messages is skipped");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_leaves_a_request_of_native_tools_unchanged() {
    let index = Arc::new(index("weather", &[], &[]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [
            {"type": "function", "function": {"name": "local_tool"}},
            {"type": "function", "name": "second_tool"}
        ],
        "messages": [{"role": "user", "content": "which tool"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("native tools are left alone");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_treats_function_shaped_tools_as_native() {
    let index = Arc::new(index("weather", &[], &["weather_tool"]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [
            {"type": "function", "name": "weather_tool"},
            {"type": "function", "function": {"name": "weather_tool"}},
            {"name": "weather_tool"}
        ],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("the tools are filtered");
    assert_eq!(
        request.get("tools"),
        Some(&json!([
            {"type": "function", "name": "weather_tool"},
            {"type": "function", "function": {"name": "weather_tool"}}
        ]))
    );
    assert_eq!(
        stat(&request, "litellm_semantic_filter_stats").as_deref(),
        Some("1->0")
    );
    assert_eq!(
        stat(&request, "litellm_semantic_filter_tools").as_deref(),
        Some("")
    );
}

#[tokio::test]
async fn pre_call_leaves_tools_when_the_plain_filter_fails() {
    let (logs, _guard) = capture_logs();
    let mut broken = index("weather", &[], &["weather_tool"]);
    broken.failure = Some(SemanticFilterError::Failed("boom".to_owned()));
    let index = Arc::new(broken);
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"name": "weather_tool"}],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("a filter failure keeps the request");
    assert_eq!(request, before);
    assert!(
        logs.text()
            .contains("Semantic tool filter hook failed: boom. Proceeding with all tools.")
    );
}

#[tokio::test]
async fn pre_call_returns_a_context_window_error_from_the_plain_filter() {
    let mut broken = index("weather", &[], &["weather_tool"]);
    broken.failure = Some(SemanticFilterError::ContextWindow("too long".to_owned()));
    let index = Arc::new(broken);
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"name": "weather_tool"}],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let result = hook
        .pre_call(&principal(), &mut request, CallType::Acompletion)
        .await;
    assert_eq!(
        result,
        Err(ContextWindowError {
            message: "too long".to_owned()
        })
    );
}

#[tokio::test]
async fn pre_call_expands_and_narrows_gateway_references() {
    let index = Arc::new(index(
        "what is the weather",
        &["weather_tool"],
        &["weather_tool", "search_tool"],
    ));
    let mut runtime = FakeRuntime::new(Arc::clone(&index));
    runtime.expanded = tools(json!([
        {"type": "function", "name": "weather_tool", "description": "weather"},
        {"type": "function", "name": "search_tool", "description": "search"}
    ]));
    let runtime = Arc::new(runtime);
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [
            {"type": "mcp", "server_url": "litellm_proxy", "allowed_tools": ["other"]},
            {"type": "function", "function": {"name": "local_tool"}}
        ],
        "messages": [{"role": "user", "content": "what is the weather"}]
    }));
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("the references are narrowed");
    assert_eq!(
        request.get("tools"),
        Some(&json!([
            {"type": "mcp", "server_url": "litellm_proxy", "allowed_tools": ["weather_tool"]},
            {"type": "function", "function": {"name": "local_tool"}}
        ]))
    );
    assert_eq!(
        stat(&request, "litellm_semantic_filter_stats").as_deref(),
        Some("2->1")
    );
    assert_eq!(
        stat(&request, "litellm_semantic_filter_tools").as_deref(),
        Some("weather_tool")
    );
}

#[tokio::test]
async fn pre_call_narrows_only_the_served_proxy_path_references() {
    let index = Arc::new(index(
        "weather",
        &["weather_tool"],
        &["weather_tool", "search_tool"],
    ));
    let mut runtime = FakeRuntime::new(Arc::clone(&index));
    runtime.expanded = tools(json!([
        {"type": "function", "name": "weather_tool", "description": "weather"},
        {"type": "function", "name": "search_tool", "description": "search"}
    ]));
    runtime.served = BTreeSet::from(["weather".to_owned()]);
    let runtime = Arc::new(runtime);
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [
            {"type": "mcp", "server_url": "https://gateway.example/mcp/weather"},
            {"type": "mcp", "server_url": "https://gateway.example/mcp/search"}
        ],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("the served reference is narrowed");
    assert_eq!(
        request.get("tools"),
        Some(&json!([
            {
                "type": "mcp",
                "server_url": "https://gateway.example/mcp/weather",
                "allowed_tools": ["weather_tool"]
            },
            {"type": "mcp", "server_url": "https://gateway.example/mcp/search"}
        ]))
    );
}

#[tokio::test]
async fn pre_call_without_a_query_keeps_every_expanded_name() {
    let index = Arc::new(index("", &[], &[]));
    let mut runtime = FakeRuntime::new(Arc::clone(&index));
    runtime.expanded = tools(json!([
        {"type": "function", "name": "weather_tool", "description": "weather"},
        {"type": "function", "name": "search_tool", "description": "search"}
    ]));
    let runtime = Arc::new(runtime);
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"type": "mcp", "server_url": "litellm_proxy"}]
    }));
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("every expanded name is selected");
    assert_eq!(
        request.get("tools"),
        Some(&json!([{
            "type": "mcp",
            "server_url": "litellm_proxy",
            "allowed_tools": ["weather_tool", "search_tool"]
        }]))
    );
    assert_eq!(
        stat(&request, "litellm_semantic_filter_stats").as_deref(),
        Some("2->2")
    );
}

#[tokio::test]
async fn pre_call_leaves_references_when_nothing_expands() {
    let index = Arc::new(index("weather", &[], &[]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"type": "mcp", "server_url": "litellm_proxy"}],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("an empty expansion keeps the request");
    assert_eq!(request, before);
}

#[tokio::test]
async fn pre_call_leaves_references_when_the_expansion_fails() {
    let (logs, _guard) = capture_logs();
    let index = Arc::new(index("weather", &[], &[]));
    let mut runtime = FakeRuntime::new(Arc::clone(&index));
    runtime.expand_failure = Some(SemanticFilterError::Failed("boom".to_owned()));
    let runtime = Arc::new(runtime);
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"type": "mcp", "server_url": "litellm_proxy"}],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let before = request.clone();
    hook.pre_call(&principal(), &mut request, CallType::Acompletion)
        .await
        .expect("an expansion failure keeps the request");
    assert_eq!(request, before);
    assert!(
        logs.text()
            .contains("Failed to expand MCP references: boom")
    );
}

#[tokio::test]
async fn pre_call_returns_a_context_window_error_from_the_expansion() {
    let index = Arc::new(index("weather", &[], &[]));
    let mut runtime = FakeRuntime::new(Arc::clone(&index));
    runtime.expand_failure = Some(SemanticFilterError::ContextWindow("too long".to_owned()));
    let runtime = Arc::new(runtime);
    let hook = hook(Arc::clone(&index), runtime);
    let mut request = data(json!({
        "tools": [{"type": "mcp", "server_url": "litellm_proxy"}],
        "messages": [{"role": "user", "content": "weather"}]
    }));
    let result = hook
        .pre_call(&principal(), &mut request, CallType::Acompletion)
        .await;
    assert_eq!(
        result,
        Err(ContextWindowError {
            message: "too long".to_owned()
        })
    );
}

#[test]
fn truncate_csv_keeps_a_csv_that_fits() {
    assert_eq!(truncate_csv_at_name("abc,def", 7_usize), "abc,def");
}

#[test]
fn truncate_csv_drops_the_name_that_crosses_the_limit() {
    assert_eq!(truncate_csv_at_name("ab,cd", 4_usize), "ab");
}

#[test]
fn truncate_csv_returns_empty_when_the_first_name_does_not_fit() {
    let csv = "a".repeat(151_usize);
    assert_eq!(truncate_csv_at_name(&csv, 150_usize), "");
}

#[test]
fn truncate_csv_returns_empty_when_no_comma_is_in_the_head() {
    assert_eq!(truncate_csv_at_name("abcdef", 3_usize), "");
}

#[test]
fn truncate_csv_keeps_a_name_that_ends_exactly_at_the_limit() {
    let name = "a".repeat(150_usize);
    let csv = format!("{name},tail");
    assert_eq!(truncate_csv_at_name(&csv, 150_usize), name);
}

#[test]
fn response_headers_returns_nothing_without_stats() {
    let request = data(json!({"metadata": {}}));
    assert!(SemanticToolFilterHook::response_headers(&request).is_empty());
}

#[test]
fn response_headers_reports_stats_and_selected_names() {
    let request = data(json!({
        "metadata": {
            "litellm_semantic_filter_stats": "3->2",
            "litellm_semantic_filter_tools": "weather_tool,search_tool"
        }
    }));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert_eq!(
        headers.get("x-litellm-semantic-filter").map(String::as_str),
        Some("3->2")
    );
    assert_eq!(
        headers
            .get("x-litellm-semantic-filter-tools")
            .map(String::as_str),
        Some("weather_tool,search_tool")
    );
}

#[test]
fn response_headers_read_litellm_metadata_when_present() {
    let request = data(json!({
        "metadata": {"litellm_semantic_filter_stats": "1->0"},
        "litellm_metadata": {"litellm_semantic_filter_stats": "2->1"}
    }));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert_eq!(
        headers.get("x-litellm-semantic-filter").map(String::as_str),
        Some("2->1")
    );
}

#[test]
fn response_headers_return_nothing_for_empty_stats() {
    let request = data(json!({"metadata": {"litellm_semantic_filter_stats": ""}}));
    assert!(SemanticToolFilterHook::response_headers(&request).is_empty());
}

#[test]
fn response_headers_ignore_a_stats_value_that_is_not_text() {
    let request = data(json!({"metadata": {"litellm_semantic_filter_stats": 5}}));
    assert!(SemanticToolFilterHook::response_headers(&request).is_empty());
}

#[test]
fn response_headers_ignore_a_metadata_bucket_that_is_not_an_object() {
    let request = data(json!({"metadata": "not an object"}));
    assert!(SemanticToolFilterHook::response_headers(&request).is_empty());
}

#[test]
fn response_headers_omit_the_names_header_when_the_csv_is_empty() {
    let request = data(json!({
        "metadata": {
            "litellm_semantic_filter_stats": "1->0",
            "litellm_semantic_filter_tools": ""
        }
    }));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert_eq!(headers.len(), 1_usize);
    assert!(headers.contains_key("x-litellm-semantic-filter"));
}

#[test]
fn response_headers_cut_a_long_csv_at_a_whole_name() {
    let name = "a".repeat(150_usize);
    let request = data(json!({
        "metadata": {
            "litellm_semantic_filter_stats": "2->2",
            "litellm_semantic_filter_tools": format!("{name},tail")
        }
    }));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert_eq!(
        headers
            .get("x-litellm-semantic-filter-tools")
            .map(String::as_str),
        Some(name.as_str())
    );
}

#[test]
fn response_headers_omit_the_names_header_when_the_first_name_is_too_long() {
    let request = data(json!({
        "metadata": {
            "litellm_semantic_filter_stats": "1->1",
            "litellm_semantic_filter_tools": "b".repeat(151_usize)
        }
    }));
    let headers = SemanticToolFilterHook::response_headers(&request);
    assert!(!headers.contains_key("x-litellm-semantic-filter-tools"));
}

#[test]
fn config_resolves_litellm_defaults() {
    let resolved = config("{}").resolve();
    assert_eq!(resolved, settings(false));
    assert_eq!(resolved.embedding_model, "text-embedding-3-small");
    assert_eq!(resolved.top_k, 10_usize);
    assert_eq!(resolved.similarity_threshold.to_bits(), 0.3_f64.to_bits());
}

#[test]
fn config_keeps_explicit_values_including_zero() {
    let resolved = config(
        r#"{"enabled": true, "embedding_model": "custom", "top_k": 0, "similarity_threshold": 0.0}"#,
    )
    .resolve();
    assert!(resolved.enabled);
    assert_eq!(resolved.embedding_model, "custom");
    assert_eq!(resolved.top_k, 0_usize);
    assert_eq!(resolved.similarity_threshold.to_bits(), 0.0_f64.to_bits());
}

#[test]
fn config_treats_a_negative_top_k_as_zero() {
    let resolved = config(r#"{"enabled": true, "top_k": -3}"#).resolve();
    assert_eq!(resolved.top_k, 0_usize);
}

fn config(text: &str) -> SemanticToolFilterConfig {
    serde_json::from_str(text).expect("the config fixture parses")
}

#[tokio::test]
async fn initialize_returns_none_without_a_config() {
    let index = Arc::new(index("weather", &[], &[]));
    let runtime = dyn_runtime(&Arc::new(FakeRuntime::new(index)));
    let hook = SemanticToolFilterHook::initialize_from_config(None, Some(&runtime)).await;
    assert!(hook.is_none());
}

#[tokio::test]
async fn initialize_returns_none_when_disabled() {
    let index = Arc::new(index("weather", &[], &[]));
    let runtime = dyn_runtime(&Arc::new(FakeRuntime::new(index)));
    let disabled = config(r#"{"enabled": false}"#);
    let hook =
        SemanticToolFilterHook::initialize_from_config(Some(&disabled), Some(&runtime)).await;
    assert!(hook.is_none());
    let missing = config(r#"{"embedding_model": "custom"}"#);
    let hook = SemanticToolFilterHook::initialize_from_config(Some(&missing), Some(&runtime)).await;
    assert!(hook.is_none());
}

#[tokio::test]
async fn initialize_returns_none_without_a_router() {
    let (logs, _guard) = capture_logs();
    let enabled = config(r#"{"enabled": true}"#);
    let hook = SemanticToolFilterHook::initialize_from_config(Some(&enabled), None).await;
    assert!(hook.is_none());
    assert!(
        logs.text()
            .contains("Cannot initialize semantic filter: llm_router is None")
    );
}

#[tokio::test]
async fn initialize_builds_the_hook_with_defaults() {
    let index = Arc::new(index("weather", &[], &[]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let expected = settings(true);
    let enabled = config(r#"{"enabled": true}"#);
    let hook = SemanticToolFilterHook::initialize_from_config(
        Some(&enabled),
        Some(&dyn_runtime(&runtime)),
    )
    .await
    .expect("the hook initializes");
    assert_eq!(hook.settings, expected);
    assert_eq!(
        runtime
            .built
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        vec![expected]
    );
    assert!(hook.index.is_ready().await);
}

#[tokio::test]
async fn initialize_uses_the_configured_values() {
    let index = Arc::new(index("weather", &[], &[]));
    let runtime = Arc::new(FakeRuntime::new(Arc::clone(&index)));
    let configured = config(
        r#"{"enabled": true, "embedding_model": "custom", "top_k": 3, "similarity_threshold": 0.7}"#,
    );
    let hook = SemanticToolFilterHook::initialize_from_config(
        Some(&configured),
        Some(&dyn_runtime(&runtime)),
    )
    .await
    .expect("the hook initializes");
    assert_eq!(hook.settings.embedding_model, "custom");
    assert_eq!(hook.settings.top_k, 3_usize);
    assert_eq!(
        hook.settings.similarity_threshold.to_bits(),
        0.7_f64.to_bits()
    );
}

#[tokio::test]
async fn initialize_returns_none_when_the_build_fails() {
    let (logs, _guard) = capture_logs();
    let index = Arc::new(index("weather", &[], &[]));
    let mut runtime = FakeRuntime::new(index);
    runtime.build_failure = Some(SemanticFilterError::Failed("boom".to_owned()));
    let runtime = dyn_runtime(&Arc::new(runtime));
    let enabled = config(r#"{"enabled": true}"#);
    let hook = SemanticToolFilterHook::initialize_from_config(Some(&enabled), Some(&runtime)).await;
    assert!(hook.is_none());
    assert!(
        logs.text()
            .contains("Failed to initialize MCP semantic tool filter: boom")
    );
}
