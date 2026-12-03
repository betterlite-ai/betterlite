use std::collections::BTreeSet;

use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_ip_filter::{IpFilteredIds, filter_server_ids_by_ip_with_info};
use betterlite_mcp::rest_access::acting::resolve_acting_auth;
use betterlite_mcp::rest_access::allowed::AccessContexts;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};

use crate::error_body::ModelError;
use crate::mcp::catalog_guard::guard::GuardrailHook;
use crate::model_query::read_query;

use super::ToolListState;
use super::aggregate::{AggregateRequest, list_aggregate};
use super::error::{ToolFetchError, ToolListError};
use super::facts::{CallerFacts, RequestFacts};
use super::ports::ToolListDeps;
use super::reply::ToolListReply;
use super::single::{SingleRequest, list_single};
use super::types::{ToolsBody, VirtualToolDefinition};

pub struct ToolListRequest<'request> {
    pub query: Option<&'request str>,
    pub header_pairs: &'request [(&'request [u8], &'request [u8])],
    pub peer: Option<&'request str>,
    pub base_url: Option<&'request str>,
    pub request_path: &'request str,
    pub original_path: Option<&'request str>,
}

#[must_use]
pub async fn respond<P, H>(
    state: &ToolListState<P, H>,
    auth: &UserAPIKeyAuth,
    request: ToolListRequest<'_>,
) -> ToolListReply
where
    P: ToolListDeps,
    H: GuardrailHook + Sync,
{
    let params = match QueryParams::read(request.query) {
        Ok(params) => params,
        Err(error) => return ToolListReply::model_error(error),
    };
    let facts = match RequestFacts::read(&request, &state.network) {
        Ok(facts) => facts,
        Err(error) => return header_failure_reply(&error),
    };
    // reject_disallowed_mcp_client sits outside the try block, so its rejection always propagates
    if let Err(error) = state.ports.reject_client(&facts.raw, auth) {
        return rejection_reply(&error);
    }
    match run(state, auth, &params, &facts).await {
        Ok(reply) => reply,
        Err((error, server_present)) => failure_reply(&error, Some(&facts), server_present),
    }
}

async fn run<P, H>(
    state: &ToolListState<P, H>,
    auth: &UserAPIKeyAuth,
    params: &QueryParams,
    facts: &RequestFacts,
) -> Result<ToolListReply, (ToolListError, bool)>
where
    P: ToolListDeps,
    H: GuardrailHook + Sync,
{
    // Before the mcp_server_name fallback the query's own server_id is what the error path decides on
    let original_present = params
        .server_id
        .as_deref()
        .is_some_and(|value| !value.is_empty());
    let acting = resolve_acting_auth(params.toolset_name.as_deref(), auth, state.ports.as_ref())
        .await
        .map_err(|error| (ToolListError::Access(error), original_present))?;
    let server_present = params.server_present();
    let apply_tool_filters = !(params.include_disabled && user_api_key_has_admin_view(&acting));
    let caller = CallerFacts::read(&acting).map_err(|error| (error, server_present))?;
    if virtual_tools_apply(
        apply_tool_filters,
        params.merged(),
        params.toolset_name.as_deref(),
        &caller,
    ) {
        return Ok(virtual_tools_reply(state.ports.virtual_tool_definitions()));
    }
    let allowed = allowed_ids(
        state.ports.as_ref(),
        &state.registry,
        &acting,
        facts.client_ip.as_deref(),
    )
    .await
    .map_err(|error| (error, server_present))?;
    let targets = ListTargets {
        facts,
        auth: &acting,
        caller: &caller,
        params,
        allowed: &allowed,
        apply_filters: apply_tool_filters,
        server_present,
    };
    list_targets(state, targets).await
}

struct ListTargets<'request> {
    facts: &'request RequestFacts,
    auth: &'request UserAPIKeyAuth,
    caller: &'request CallerFacts,
    params: &'request QueryParams,
    allowed: &'request IpFilteredIds,
    apply_filters: bool,
    server_present: bool,
}

async fn list_targets<P, H>(
    state: &ToolListState<P, H>,
    targets: ListTargets<'_>,
) -> Result<ToolListReply, (ToolListError, bool)>
where
    P: ToolListDeps,
    H: GuardrailHook + Sync,
{
    match targets.params.merged().filter(|value| !value.is_empty()) {
        Some(requested) => {
            let request = SingleRequest {
                facts: targets.facts,
                auth: targets.auth,
                caller: targets.caller,
                requested,
                allowed: &targets.allowed.server_ids,
            };
            list_single(state, request, targets.apply_filters)
                .await
                .map_err(|error| (error, targets.server_present))
        }
        None => {
            let request = AggregateRequest {
                facts: targets.facts,
                auth: targets.auth,
                caller: targets.caller,
                filtered: targets.allowed,
                apply_filters: targets.apply_filters,
            };
            list_aggregate(state, request)
                .await
                .map_err(|error| (error, false))
        }
    }
}

fn virtual_tools_apply(
    apply_filters: bool,
    merged_server_id: Option<&str>,
    toolset_name: Option<&str>,
    caller: &CallerFacts,
) -> bool {
    apply_filters
        && merged_server_id.is_none()
        && toolset_name.is_none()
        && caller.tool_search_enabled
}

fn virtual_tools_reply(tools: Vec<VirtualToolDefinition>) -> ToolListReply {
    ToolListReply::json(
        200,
        &ToolsBody {
            tools,
            error: None,
            message: "Successfully retrieved tools".to_owned(),
        },
    )
}

async fn allowed_ids<P>(
    ports: &P,
    registry: &SharedRegistry,
    auth: &UserAPIKeyAuth,
    client_ip: Option<&str>,
) -> Result<IpFilteredIds, ToolListError>
where
    P: AccessContexts,
{
    let contexts = ports.contexts(auth).await?;
    let mut union = BTreeSet::new();
    for context in contexts {
        union.extend(ports.allowed_servers(&context).await?);
    }
    let ids: Vec<String> = union.into_iter().collect();
    let guard = registry.read().await;
    Ok(filter_server_ids_by_ip_with_info(&guard, &ids, client_ip))
}

fn header_failure_reply(error: &ToolListError) -> ToolListReply {
    match error {
        ToolListError::Access(RestAccessError::Http { status, detail }) => {
            ToolListReply::detail(*status, detail.clone())
        }
        ToolListError::Fetch(_)
        | ToolListError::Access(RestAccessError::Port(_))
        | ToolListError::Internal(_) => failure_reply(error, None, false),
    }
}

fn rejection_reply(error: &RestAccessError) -> ToolListReply {
    match error {
        RestAccessError::Http { status, detail } => ToolListReply::detail(*status, detail.clone()),
        RestAccessError::Port(message) => {
            ToolListReply::detail(500, RestDetail::Text(message.clone()))
        }
    }
}

fn failure_reply(
    error: &ToolListError,
    facts: Option<&RequestFacts>,
    server_present: bool,
) -> ToolListReply {
    match error {
        ToolListError::Fetch(ToolFetchError::UpstreamAuth(upstream)) => {
            let base_url = facts.and_then(|facts| facts.base_url.as_deref());
            let request_path = facts.map(|facts| facts.request_path.as_str());
            ToolListReply::exception(upstream.to_http_exception(base_url, request_path))
        }
        ToolListError::Access(RestAccessError::Http { status, detail }) => {
            if *status == 404 || server_present {
                ToolListReply::detail(*status, detail.clone())
            } else {
                ToolListReply::unexpected(format!("An unexpected error occurred: {detail}"))
            }
        }
        ToolListError::Access(RestAccessError::Port(message))
        | ToolListError::Internal(message) => {
            ToolListReply::unexpected(format!("An unexpected error occurred: {message}"))
        }
        ToolListError::Fetch(ToolFetchError::Listed(error)) => {
            ToolListReply::unexpected(format!("An unexpected error occurred: {error}"))
        }
    }
}

struct QueryParams {
    server_id: Option<String>,
    mcp_server_name: Option<String>,
    toolset_name: Option<String>,
    include_disabled: bool,
}

impl QueryParams {
    fn read(raw_query: Option<&str>) -> Result<Self, ModelError> {
        let (values, [include_disabled]) = read_query(raw_query, ["include_disabled_tools"])?;
        Ok(Self {
            server_id: values.get("server_id").cloned(),
            mcp_server_name: values.get("mcp_server_name").cloned(),
            toolset_name: values.get("toolset_name").cloned(),
            include_disabled,
        })
    }

    fn merged(&self) -> Option<&str> {
        match self.server_id.as_deref() {
            Some(value) => Some(value),
            None => self.mcp_server_name.as_deref(),
        }
    }

    fn server_present(&self) -> bool {
        self.merged().is_some_and(|value| !value.is_empty())
    }
}
