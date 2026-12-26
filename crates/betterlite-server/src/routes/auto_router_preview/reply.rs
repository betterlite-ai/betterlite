use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_metadata_safety::metadata::MetadataField;
use betterlite_core::api::request_metadata_safety::snapshot;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_principal_metadata::principal::add_principal_metadata;
use betterlite_prompts::message_content::Message;
use betterlite_server_inference::auto_router_preview::RoutingAnswer;
use betterlite_server_inference::auto_router_preview::error::RoutingTestError;
use betterlite_server_management::model_listing::available::AvailableModelsRequest;
use betterlite_server_management::model_management::ports::GroupInfoPorts as _;

use super::error::TestRoutingError;
use super::{Caller, Turn};
use crate::routes::model_management::ports::RoutePorts;
use crate::routes::model_management::state::RouteState;
use crate::routing::auto_router_preview::{PreviewCall, route};

// the routing hook over the actor's request kwargs, then whether the caller may use the model it picked
pub(super) async fn answer(
    caller: &Caller<'_>,
    actor: &UserAPIKeyAuth,
    mut turn: Turn,
) -> Result<RoutingAnswer, TestRoutingError> {
    let principal: PrincipalFacts = serde_json::from_value(serde_json::to_value(actor)?)?;
    add_principal_metadata(&mut turn.kwargs, MetadataField::Metadata, &principal)?;
    // ast-grep-ignore: no-long-names
    snapshot::refresh_proxy_server_request_body_snapshot(&mut turn.kwargs, None, false);
    let messages: Vec<Message> = serde_json::from_value(serde_json::to_value(&turn.messages)?)
        .map_err(TestRoutingError::Messages)?;
    let call = PreviewCall {
        test: &turn.test,
        messages: &messages,
        request_kwargs: &mut turn.kwargs,
    };
    let routed = Box::pin(route(caller.state, call)).await?;
    let response = routed.ok_or(RoutingTestError::NoDecision)?;
    let decision = response
        .routing_decision
        .ok_or(RoutingTestError::NoDecision)?;
    let team_id = turn.test.team_id.as_deref();
    let configured = Box::pin(configured(caller, team_id, &response.model)).await?;
    Ok(RoutingAnswer {
        routed_model: response.model,
        routed_model_configured: configured,
        routing_decision: decision,
    })
}

// get_available_models_for_user scoped to the body's team, so the answer never confirms a model the caller cannot use
async fn configured(
    caller: &Caller<'_>,
    team_id: Option<&str>,
    model: &str,
) -> Result<bool, TestRoutingError> {
    let reads = RouteState::from_state(caller.state);
    let ports = RoutePorts {
        state: &reads,
        router: caller.state.shared.router.get(),
    };
    let request = AvailableModelsRequest {
        user_model: reads.user_model.as_deref(),
        team_id,
        flags: ListingFlags {
            infer_model_from_keys: reads.infer_model_from_keys,
            return_wildcard_routes: false,
            groups: AccessGroupScope {
                include: false,
                only: false,
            },
        },
    };
    let available = ports.available_models(caller.key, &request).await?;
    Ok(available.iter().any(|name| name == model))
}
