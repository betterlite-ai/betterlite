#![cfg(test)]

use betterlite_mcp::tools::schemas::McpTool;
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::ChatMcpPlanError;
use super::metadata::{
    ChunkPhase, McpMetadata, MetadataTarget, ProviderFields, add_chunk_metadata, add_metadata,
};
use super::records::{CallMode, ChatMcpPlansInput, InitialAction, InitialReply, PlannedTool};
use super::tests_support::{prepare, service};
use crate::api::api_boundaries::{ApiLimitError, JsonBoundary};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_openai::chat::MessageContent;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;
use uuid::Uuid;

#[rstest]
#[case::present(true)]
#[case::absent(false)]
fn chat_mcp_metadata(#[case] populated: bool) {
    let mut fields = ProviderFields::default();
    fields
        .extra
        .insert("provider".to_owned(), Json::Text("kept".to_owned()));
    let metadata = McpMetadata {
        mcp_list_tools: populated.then(Vec::new),
        mcp_tool_calls: None,
        mcp_call_results: None,
    };
    let mut choices = vec![Some(fields.clone()), None, Some(fields)];
    add_metadata(MetadataTarget::Messages(&mut choices), &metadata);
    assert_eq!(choices[0].as_ref().unwrap().metadata, metadata);
    assert_eq!(choices[2], choices[0]);
    assert_eq!(choices[1], None);
    assert_eq!(choices[0].as_ref().unwrap().extra.len(), 1);
    let mut hidden = None;
    add_metadata(MetadataTarget::Stream(&mut hidden), &metadata);
    assert_eq!(hidden, populated.then_some(metadata));
}

#[tokio::test]
async fn mixed_native_and_mcp_tools() {
    let request = serde_json::from_str(r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"function","function":{"name":"native"}},{"type":"mcp","server_url":"litellm_proxy","require_approval":"never"},{"type":"mcp","server_url":"litellm_proxy","require_approval":"always"}],"request":{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{"tags":["tag"]}}}"#).unwrap();
    let fetched: McpTool = serde_json::from_str(r#"{"name":"remote","inputSchema":{}}"#).unwrap();
    let result = prepare(request, vec![fetched]).await;
    assert_eq!(result.mode, CallMode::Metadata);
    assert_eq!(result.initial.tools.as_ref().unwrap().len(), 2);
    assert!(result.initial.skip_mcp_handler);
    assert_eq!(result.openai_tools.len(), 1);
    let tools = result.initial.tools.unwrap();
    assert!(matches!(&tools[0], PlannedTool::Discovered(tool) if tool.function.name == "remote"));
    assert!(
        matches!(&tools[1], PlannedTool::Native(tool) if tool.kind.as_deref() == Some("function"))
    );
    assert_eq!(tools.len(), 2);
    assert_eq!(
        result.initial.messages[0].content,
        Some(MessageContent::Text("hello".to_owned()))
    );
}

#[rstest]
#[case::automatic("never", CallMode::Execute)]
#[case::approval("always", CallMode::Metadata)]
#[tokio::test]
async fn nonstream_initial_plan(#[case] approval: &str, #[case] expected: CallMode) {
    let mut request: ChatMcpPlansInput<String> = serde_json::from_str(&format!(r#"{{"model":"test","messages":[{{"role":"user","content":"hello"}}],"tools":[{{"type":"mcp","server_url":"litellm_proxy","require_approval":"{approval}"}}],"request":{{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{{"tags":["tag"]}}}}}}"#)).unwrap();
    request
        .parameters
        .insert("acompletion".to_owned(), Json::Bool(true));
    let result = prepare(request, Vec::new()).await;
    assert_eq!(result.mode, expected);
    assert_eq!(result.follow_up.is_some(), expected == CallMode::Execute);
    assert!(!result.initial.stream);
    assert_eq!(result.initial.tools, None);
    assert!(!result.initial.parameters.contains_key("acompletion"));
}

#[tokio::test]
async fn stream_initial_plan() {
    let mut request: ChatMcpPlansInput<String> =
        serde_json::from_str(r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"mcp","server_url":"litellm_proxy","require_approval":"never"}],"request":{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{"tags":["tag"]}}}"#).unwrap();
    request.stream = true;
    request.mock_tool_calls = Some(Vec::new());
    let result = prepare(request, Vec::new()).await;
    assert_eq!(result.mode, CallMode::Execute);
    assert!(result.initial.stream);
    assert_eq!(result.initial.mock_tool_calls, Some(Vec::new()));
    let follow_up = result.follow_up.unwrap();
    assert_eq!(follow_up.mock_tool_calls, None);
    assert!(follow_up.stream);
    assert_eq!(follow_up.model, result.initial.model);
    assert_eq!(follow_up.messages, result.initial.messages);
}

#[rstest]
#[case::absent("null")]
#[case::empty("[]")]
#[case::native(r#"[{"type":"function","function":{"name":"local"}}]"#)]
#[case::remote(r#"[{"type":"mcp","server_url":"https://remote.test/mcp/external"}]"#)]
#[tokio::test]
async fn direct_preserves_arguments(#[case] tools: &str) {
    let mut request: ChatMcpPlansInput<String> = serde_json::from_str(&format!(r#"{{"model":"test","messages":[{{"role":"user","content":"hello"}}],"tools":{tools},"request":{{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{{"tags":["tag"]}}}}}}"#)).unwrap();
    request
        .parameters
        .insert("acompletion".to_owned(), Json::Bool(false));
    let original = request.tools.clone();
    let result = prepare(request, Vec::new()).await;
    assert_eq!(result.mode, CallMode::Direct);
    assert!(result.discovery.is_none());
    assert!(result.follow_up.is_none());
    assert_eq!(result.initial.model, "test");
    assert_eq!(result.initial.messages.len(), 1);
    assert_eq!(
        result.initial.parameters.get("acompletion"),
        Some(&Json::Bool(false))
    );
    assert_eq!(
        result.initial.tools,
        original.map(|items| items.into_iter().map(PlannedTool::Native).collect())
    );
}

enum MetadataField {
    Tools,
    Calls,
    Results,
}

#[rstest]
#[case::tools(MetadataField::Tools)]
#[case::calls(MetadataField::Calls)]
#[case::results(MetadataField::Results)]
fn metadata_updates_only_supplied_fields(#[case] selected: MetadataField) {
    let mut metadata = McpMetadata::default();
    match selected {
        MetadataField::Tools => metadata.mcp_list_tools = Some(Vec::new()),
        MetadataField::Calls => metadata.mcp_tool_calls = Some(Vec::new()),
        MetadataField::Results => metadata.mcp_call_results = Some(Vec::new()),
    }
    let mut messages = vec![Some(ProviderFields::default()), None];
    add_metadata(MetadataTarget::Messages(&mut messages), &metadata);
    assert_eq!(messages[0].as_ref().unwrap().metadata, metadata);
    add_metadata(
        MetadataTarget::Messages(&mut messages),
        &McpMetadata::default(),
    );
    assert_eq!(messages[0].as_ref().unwrap().metadata, metadata);
    let mut hidden = Some(McpMetadata {
        mcp_list_tools: Some(Vec::new()),
        mcp_tool_calls: Some(Vec::new()),
        mcp_call_results: Some(Vec::new()),
    });
    add_metadata(MetadataTarget::Stream(&mut hidden), &metadata);
    assert_eq!(hidden, Some(metadata.clone()));
    add_metadata(MetadataTarget::Stream(&mut hidden), &McpMetadata::default());
    assert_eq!(hidden, Some(metadata));
    add_metadata(MetadataTarget::Other, &McpMetadata::default());
}

#[rstest]
#[case::first(ChunkPhase::First, true)]
#[case::final_chunk(ChunkPhase::Final, false)]
fn chunk_metadata_uses_its_phase(#[case] phase: ChunkPhase, #[case] first: bool) {
    let metadata = McpMetadata {
        mcp_list_tools: Some(Vec::new()),
        mcp_tool_calls: Some(Vec::new()),
        mcp_call_results: Some(Vec::new()),
    };
    let mut deltas = vec![Some(ProviderFields::default()), None];
    add_chunk_metadata(&mut deltas, &metadata, phase);
    let fields = &deltas[0].as_ref().unwrap().metadata;
    assert_eq!(fields.mcp_list_tools.is_some(), first);
    assert_eq!(fields.mcp_tool_calls.is_some(), !first);
    assert_eq!(fields.mcp_call_results.is_some(), !first);
    assert_eq!(deltas[1], None);
}

#[tokio::test]
async fn discovery_preserves_context() {
    let mut request: ChatMcpPlansInput<String> = serde_json::from_str(r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"function","function":{"name":"native"}},{"type":"mcp","server_url":"litellm_proxy","require_approval":"never"}],"request":{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{"tags":["tag"]}}}"#).unwrap();
    request.request.user_api_key_auth = Some("principal".to_owned());
    request.request.model = Some("stale".to_owned());
    request.request.secret_fields = Some(
        serde_json::from_str(r#"{"raw_headers":{"x-mcp-auth":"Bearer case-secret"}}"#).unwrap(),
    );
    let fetched: McpTool = serde_json::from_str(r#"{"name":"remote","inputSchema":{}}"#).unwrap();
    let result = prepare(request, vec![fetched.clone(), fetched]).await;
    let discovered = result.discovery.unwrap();
    assert_eq!(
        discovered.context.user_api_key_auth.as_deref(),
        Some("principal")
    );
    assert_eq!(discovered.context.litellm_call_id.as_deref(), Some("call"));
    assert_eq!(
        discovered.context.litellm_trace_id.as_deref(),
        Some("trace")
    );
    assert_eq!(
        discovered.context.guardrail_context.model.as_deref(),
        Some("test")
    );
    assert_eq!(
        discovered
            .context
            .headers
            .auth_header
            .as_ref()
            .unwrap()
            .expose_secret(),
        "Bearer case-secret"
    );
    assert_eq!(result.request.model.as_deref(), Some("stale"));
    assert_eq!(
        discovered.tool_server_map.get("remote"),
        Some(&String::new())
    );
}

#[rstest]
#[case::equal(4096, true)]
#[case::too_large(4095, false)]
#[tokio::test]
async fn request_byte_limit(#[case] cap: usize, #[case] accepted: bool) {
    let mut planner = service(Vec::new());
    planner.discovery.limits.max_json_bytes = cap;
    let request = serde_json::from_str(r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"tools":null,"request":{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{"tags":["tag"]}}}"#).unwrap();
    let result = planner
        .prepare(&request, &context(None), JsonBoundary { known_bytes: 4096 })
        .await;
    if accepted {
        result.unwrap();
    } else {
        assert!(matches!(
            result,
            Err(ChatMcpPlanError::Limit(ApiLimitError::JsonTooLarge {
                observed: 4096,
                limit: 4095
            }))
        ));
    }
}

#[rstest]
#[case::no_deadline(None, 10)]
#[case::short_deadline(Some(3), 3)]
#[case::long_deadline(Some(20), 10)]
#[case::expired(Some(0), 0)]
#[tokio::test(start_paused = true)]
async fn preparation_deadline(#[case] seconds: Option<u64>, #[case] waited: u64) {
    let mut planner = service(Vec::new());
    planner.discovery.listing.1 = Duration::from_secs(30);
    let request = serde_json::from_str(r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"mcp","server_url":"litellm_proxy"}],"request":{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{"tags":["tag"]}}}"#).unwrap();
    let deadline = seconds.map(|value| {
        SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_secs(value))
            .unwrap()
    });
    let start = Instant::now();
    let result = planner
        .prepare(
            &request,
            &context(deadline),
            JsonBoundary { known_bytes: 4096 },
        )
        .await;
    assert!(
        matches!(result, Err(ChatMcpPlanError::Timeout { source }) if source.is_some() == (waited != 0))
    );
    assert_eq!(start.elapsed(), Duration::from_secs(waited));
}

#[rstest]
#[case::input(0, 0, false)]
#[case::output(1, 2, false)]
#[case::at_limit(1, 1, true)]
#[tokio::test]
async fn item_limits(#[case] limit: usize, #[case] fetched: usize, #[case] accepted: bool) {
    let tool: McpTool = serde_json::from_str(r#"{"name":"first","inputSchema":{}}"#).unwrap();
    let tools = (0..fetched)
        .map(|index| McpTool {
            name: index.to_string(),
            ..tool.clone()
        })
        .collect();
    let mut planner = service(tools);
    planner.discovery.limits.max_items = limit;
    let request = serde_json::from_str(r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"mcp","server_url":"litellm_proxy"}],"request":{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{"tags":["tag"]}}}"#).unwrap();
    let result = planner
        .prepare(&request, &context(None), JsonBoundary { known_bytes: 4096 })
        .await;
    if accepted {
        result.unwrap();
    } else {
        assert!(matches!(
            result,
            Err(ChatMcpPlanError::Limit(ApiLimitError::TooManyItems { .. }))
        ));
    }
}

fn context(deadline: Option<SystemTime>) -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline,
        privacy: false,
    })
}

#[rstest]
#[case::absent(r#"{"type":"mcp","server_url":"litellm_proxy"}"#)]
#[case::null(r#"{"type":"mcp","server_url":"litellm_proxy","require_approval":null}"#)]
#[case::selective(r#"{"type":"mcp","server_url":"litellm_proxy","require_approval":{"never":{"tool_names":["lookup"]}}}"#)]
#[tokio::test]
async fn approval_defaults(#[case] gateway: &str) {
    let mut request: ChatMcpPlansInput<String> = serde_json::from_str(&format!(r#"{{"model":"test","messages":[{{"role":"user","content":"hello"}}],"tools":[{gateway}],"request":{{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{{"tags":["tag"]}}}}}}"#)).unwrap();
    request.mock_tool_calls = Some(Vec::new());
    let result = prepare(request, Vec::new()).await;
    assert_eq!(result.mode, CallMode::Metadata);
    assert_eq!(result.initial.mock_tool_calls, Some(Vec::new()));
    assert!(result.follow_up.is_none());
}

#[tokio::test]
async fn null_defaults_and_past_deadline() {
    let request: ChatMcpPlansInput<String> = serde_json::from_str(
        r#"{"model":"test","messages":[],"request":{},"stream":null,"parameters":null}"#,
    )
    .unwrap();
    assert!(!request.stream);
    assert!(request.parameters.is_empty());
    let deadline = SystemTime::UNIX_EPOCH
        .checked_sub(Duration::from_secs(1))
        .unwrap();
    let result = service(Vec::new())
        .prepare(
            &request,
            &context(Some(deadline)),
            JsonBoundary { known_bytes: 4096 },
        )
        .await;
    assert!(
        matches!(result, Err(ChatMcpPlanError::Expired(source)) if source.duration() == Duration::from_secs(1))
    );
}

#[rstest]
#[case::ordinary(
    CallMode::Direct,
    false,
    InitialReply::Completion,
    InitialAction::Return
)]
#[case::approval(
    CallMode::Metadata,
    false,
    InitialReply::Stream,
    InitialAction::AttachMetadata
)]
#[case::other(CallMode::Metadata, false, InitialReply::Other, InitialAction::Return)]
#[case::stream_fallback(
    CallMode::Execute,
    true,
    InitialReply::Completion,
    InitialAction::AttachMetadata
)]
#[case::unexpected_stream(CallMode::Execute, false, InitialReply::Stream, InitialAction::Return)]
#[case::stream_loop(CallMode::Execute, true, InitialReply::Stream, InitialAction::RunTools)]
#[case::completion_loop(
    CallMode::Execute,
    false,
    InitialReply::Completion,
    InitialAction::RunTools
)]
#[tokio::test]
async fn initial_response_transition(
    #[case] mode: CallMode,
    #[case] stream: bool,
    #[case] reply: InitialReply,
    #[case] expected: InitialAction,
) {
    let mut plan = prepare(serde_json::from_str(r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"tools":null,"request":{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{"tags":["tag"]}}}"#).unwrap(), Vec::new()).await;
    plan.mode = mode;
    plan.initial.stream = stream;
    assert_eq!(plan.after_initial(reply), expected);
}

#[tokio::test]
async fn mock_calls_share_the_item_cap() {
    let mut request: ChatMcpPlansInput<String> = serde_json::from_str(r#"{"model":"test","messages":[{"role":"user","content":"hello"}],"tools":null,"request":{"litellm_trace_id":"trace","litellm_call_id":"call","metadata":{"tags":["tag"]}}}"#).unwrap();
    let call = serde_json::from_str(
        r#"{"id":"call","type":"function","function":{"name":"lookup","arguments":"{}"}}"#,
    )
    .unwrap();
    request.mock_tool_calls = Some(vec![call; 2]);
    let mut planner = service(Vec::new());
    planner.discovery.limits.max_items = 1;
    let result = planner
        .prepare(&request, &context(None), JsonBoundary { known_bytes: 4096 })
        .await;
    assert!(matches!(
        result,
        Err(ChatMcpPlanError::Limit(ApiLimitError::TooManyItems {
            observed: 2,
            limit: 1
        }))
    ));
}
