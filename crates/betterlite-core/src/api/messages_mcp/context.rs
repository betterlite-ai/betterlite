use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;

use crate::api::responses_mcp_discovery::records::{GuardrailContext, McpRequestContext};
use crate::api::responses_mcp_execute::records::CallContext;

use super::MessagesMcpInput;

// the context B949 resolved, in the shape B950 takes, with every round carrying the same auth and guardrail facts
pub(super) fn call_context(
    context: &McpRequestContext<UserAPIKeyAuth>,
    input: &MessagesMcpInput,
) -> CallContext {
    CallContext {
        auth: context.user_api_key_auth.clone(),
        principal: input.principal.clone(),
        call_id: context.litellm_call_id.clone(),
        trace_id: context.litellm_trace_id.clone(),
        tags: context.request_tags.iter().filter_map(tag_text).collect(),
        guardrail_context: guardrail_context(&context.guardrail_context),
        proxy_logging: input.proxy_logging,
        key_header_name: input.key_header_name.clone(),
        upstream_header_names: input.upstream_header_names.clone(),
    }
}

// MCPRequestContext.resolve_guardrail_context hands call_tool {"model", "metadata"}, and the hooks read their selections out of metadata
fn guardrail_context(context: &GuardrailContext) -> BTreeMap<String, Json> {
    let mut fields = BTreeMap::new();
    if let Some(model) = &context.model {
        fields.insert("model".to_owned(), Json::Text(model.clone()));
    }
    fields.insert(
        "metadata".to_owned(),
        Json::Object(context.metadata.clone()),
    );
    fields
}

fn tag_text(value: &Json) -> Option<String> {
    match value {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
