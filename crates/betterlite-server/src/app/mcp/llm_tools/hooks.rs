use super::McpLlmTools;
use crate::{
    guardrails::{
        callback_caps::errors::ProxyHookError,
        post_call_hooks::{PostCallServices, mcp_result::post_mcp_call_hook},
    },
    mcp_proxy_hooks::ProxyLoggingHooks,
    proxy_logging::{
        hook_ports::{a2a_text::A2aResponseText, deferral::PolicyDeferral, live::LiveGuardrails},
        state::callbacks::callbacks,
        stream_guardrails::stream_parts,
        translations::stream::stream_translations,
    },
    state::ServerState,
};
use betterlite_core::api::{
    request_destination::RequestData, responses_mcp_execute::error::ExecuteError,
};
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use std::sync::Arc;
pub(super) fn services(state: &ServerState, hooks: &ProxyLoggingHooks) -> Option<PostCallServices> {
    let logging = &hooks.logging;
    let parts = stream_parts(logging)?;
    let live = Arc::new(LiveGuardrails {
        logging: Arc::downgrade(logging),
    });
    let translations = stream_translations(state, live).ok()?;
    Some(PostCallServices {
        pipelines: Arc::clone(&parts.pipelines),
        deployments: parts.deployments.clone(),
        pipeline_callbacks: Arc::clone(&parts.pipeline_callbacks),
        deferral: Arc::new(PolicyDeferral {
            policies: Arc::clone(&hooks.policies),
            logging: Arc::downgrade(logging),
        }),
        a2a_text: Arc::new(A2aResponseText),
        stream_translation: Arc::new(translations),
    })
}
pub(super) fn rejected(error: ProxyHookError) -> ExecuteError {
    tracing::warn!(%error,"MCP post-call hook failed");
    ExecuteError::Guardrail {
        guardrail: "post_mcp_call".to_owned(),
    }
}
pub(super) async fn guard<A>(
    ports: &McpLlmTools<A>,
    data: &RequestData,
    response: CallToolResult,
) -> Result<CallToolResult, ExecuteError> {
    let logging = &ports.hooks.logging;
    let listed = callbacks(logging).await;
    let caps = logging.core.capability_cache.capabilities(&listed);
    if !caps.guardrails.has_guardrail {
        return Ok(response);
    }
    let services = ports.post.as_deref().ok_or(ExecuteError::Logging)?;
    let mut request = convert(data).map_err(rejected)?;
    let guarded = Box::pin(post_mcp_call_hook(
        services,
        convert(&response).map_err(rejected)?,
        &mut request,
        ports.key.as_deref(),
        &caps,
    ))
    .await
    .map_err(rejected)?;
    convert(&guarded).map_err(rejected)
}
