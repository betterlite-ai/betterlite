use std::collections::BTreeSet;

use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::registry_ip_filter::{self as ip_filter, IpFilteredIds};
use betterlite_mcp::rest_access::acting::resolve_acting_auth;
use betterlite_mcp::rest_access::allowed::AccessContexts;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use http::Extensions;

use crate::error_body::ModelError;
use crate::mcp::catalog_guard::guard::GuardrailHook;
use crate::model_query::read_query;

use super::ToolListState;
use super::aggregate::list_aggregate;
use super::error::{ToolFetchError, ToolListError};
use super::facts::{CallerFacts, RequestFacts};
use super::fetch::ToolFetchContext;
use super::ports::ToolListDeps;
use super::reply::ToolListReply;
use super::single::{SingleRequest, list_single};

pub struct ToolListRequest<'request> {
    pub extensions: Option<&'request Extensions>,
    pub query: Option<&'request str>,
    pub header_pairs: &'request [(&'request [u8], &'request [u8])],
    pub peer: Option<&'request str>,
    pub base_url: Option<&'request str>,
    pub request_path: &'request str,
    pub original_path: Option<&'request str>,
}

pub async fn respond<P, H>(
    state: &ToolListState<P, H>,
    auth: &UserAPIKeyAuth,
    request: ToolListRequest<'_>,
) -> ToolListReply
where
    P: ToolListDeps,
    H: GuardrailHook + Send + Sync,
{
    let params = match QueryParams::read(request.query) {
        Ok(params) => params,
        Err(error) => return ToolListReply::model_error(error),
    };
    let facts = match RequestFacts::read(&request, &state.network) {
        Ok(facts) => facts,
        Err(error) => return failure_reply(&error, None, true),
    };
    // reject_disallowed_mcp_client sits outside the try block, so its rejection always propagates
    if let Err(error) = state.ports.reject_client(&facts.raw, auth).await {
        return match error {
            RestAccessError::Http { status, detail } => {
                ToolListReply::json(status, &DetailBody { detail: &detail })
            }
            RestAccessError::Port(message) => ToolListReply::json(
                500,
                &DetailBody {
                    detail: &RestDetail::Text(message),
                },
            ),
        };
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
    H: GuardrailHook + Send + Sync,
{
    // Before the mcp_server_name fallback the query's own server_id is what the error path decides on
    let server_id = params.server_id.as_deref();
    let original_present = server_id.is_some_and(|value| !value.is_empty());
    let acting = resolve_acting_auth(params.toolset_name.as_deref(), auth, state.ports.as_ref())
        .await
        .map_err(|error| (ToolListError::Access(error), original_present))?;
    let server_present = params.merged().is_some_and(|value| !value.is_empty());
    let apply_tool_filters = !(params.include_disabled && user_api_key_has_admin_view(&acting));
    let caller = CallerFacts::read(&acting).map_err(|error| (error, server_present))?;
    if apply_tool_filters
        && params.merged().is_none()
        && params.toolset_name.is_none()
        && caller.tool_search_enabled
    {
        return Ok(ToolListReply::success(
            state.ports.virtual_tool_definitions(),
        ));
    }
    let allowed = allowed_ids(
        state.ports.as_ref(),
        &state.registry,
        &acting,
        facts.client_ip.as_deref(),
    )
    .await
    .map_err(|error| (error, server_present))?;
    let context = ToolFetchContext {
        facts,
        auth: &acting,
        caller: &caller,
        apply_filters: apply_tool_filters,
        guardrails: true,
        prefetched: None,
    };
    list_targets(state, &context, &allowed, params, server_present).await
}

async fn list_targets<P, H>(
    state: &ToolListState<P, H>,
    context: &ToolFetchContext<'_>,
    allowed: &IpFilteredIds,
    params: &QueryParams,
    server_present: bool,
) -> Result<ToolListReply, (ToolListError, bool)>
where
    P: ToolListDeps,
    H: GuardrailHook + Send + Sync,
{
    match params.merged().filter(|value| !value.is_empty()) {
        Some(requested) => {
            let request = SingleRequest {
                requested,
                allowed: &allowed.server_ids,
            };
            list_single(state, request, context)
                .await
                .map_err(|error| (error, server_present))
        }
        None => list_aggregate(state, allowed, context)
            .await
            .map_err(|error| (error, false)),
    }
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
    // ast-grep-ignore: no-long-names - a merged B10145 helper whose name the reference fixes
    Ok(ip_filter::filter_server_ids_by_ip_with_info(
        &guard, &ids, client_ip,
    ))
}

fn failure_reply(
    error: &ToolListError,
    facts: Option<&RequestFacts>,
    server_present: bool,
) -> ToolListReply {
    match error {
        ToolListError::Fetch(ToolFetchError::UpstreamAuth(upstream)) => {
            let base_url = facts.and_then(|record| record.base_url.as_deref());
            let request_path = facts.map(|record| record.request_path.as_str());
            ToolListReply::exception(upstream.to_http_exception(base_url, request_path))
        }
        ToolListError::Access(RestAccessError::Http { status, detail }) => {
            if *status == 404 || server_present {
                ToolListReply::json(*status, &DetailBody { detail })
            } else {
                ToolListReply::unexpected(format!("An unexpected error occurred: {detail}"))
            }
        }
        ToolListError::Access(RestAccessError::Port(message)) => {
            ToolListReply::unexpected(format!("An unexpected error occurred: {message}"))
        }
        ToolListError::AuthDecode(_)
        | ToolListError::Serde(_)
        | ToolListError::Pinned(_)
        | ToolListError::Filter(_)
        | ToolListError::Fetch(ToolFetchError::Listed(_)) => {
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
        self.server_id
            .as_deref()
            .or(self.mcp_server_name.as_deref())
    }
}
