use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::fallback_attempts::metadata::{request_metadata, write_metadata_state};
use betterlite_router::fallback_plans::groups::{
    clear_pre_routing_selection, get_pre_routing_selection, record_pre_routing_selection,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{ErrorStamps, HookStamps};
use betterlite_sdk::router_completion::types::{Deployment, RouterError};

use super::errors::{integer, text};
use crate::router_source::RouterSource;

// B017's deployment num_retries and failed deployment id stamps on a router error.
pub struct StampsAdapter {
    pub source: Arc<dyn RouterSource>,
}

// Recovery restarts with the pre-selection kwargs and only the live attempt's tier selection.
pub fn stamp_snapshot(snapshot: &mut RequestMap, stamps: &HookStamps) {
    let mut state = request_metadata(snapshot);
    clear_pre_routing_selection(&mut state);
    if let Some(selected) = &stamps.selection {
        record_pre_routing_selection(&mut state, selected);
    }
    write_metadata_state(snapshot, &state);
}

impl StampsAdapter {
    // _set_deployment_num_retries_on_exception reads a number or a numeric string and ignores anything else.
    fn deployment_retries(deployment: &Deployment) -> Option<i64> {
        let value = deployment.litellm_params.get("num_retries")?;
        if let Json::Text(raw) = value {
            raw.trim().parse::<i64>().ok()
        } else {
            integer(value)
        }
    }

    // _stamp_failed_deployment_id_with_effective_model_info prefers the model_info the kwargs carry.
    fn failed_id<'request>(
        deployment: &'request Deployment,
        request: &'request RequestMap,
    ) -> Option<&'request str> {
        let effective: &'request JsonObject = match request.get("model_info") {
            Some(Json::Object(info)) => info,
            None
            | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
                &deployment.model_info
            }
        };
        text(effective, "id")
    }
}

impl ErrorStamps for StampsAdapter {
    fn stamp(&self, error: &mut RouterError, deployment: &Deployment, request: &RequestMap) {
        if self.source.current().is_err() {
            return;
        }
        if error.timeout.is_none() {
            error.timeout = request.get("timeout").cloned().map(Box::new);
        }
        if error.num_retries.is_none() {
            error.num_retries = Self::deployment_retries(deployment);
        }
        if error.failed_deployment_id.is_none() {
            error.failed_deployment_id = Self::failed_id(deployment, request).map(str::to_owned);
        }
    }

    fn pre_routing_stamps(&self, request: &RequestMap) -> HookStamps {
        hook_stamps(request)
    }
}

// get_pre_routing_selection and the model_group of the bucket the router reads, as the hook left them on the attempt's request
pub(crate) fn hook_stamps(request: &RequestMap) -> HookStamps {
    let state = request_metadata(request);
    let selection = get_pre_routing_selection(&state).map(str::to_owned);
    let bucket = if state.litellm_metadata.present {
        state.litellm_metadata
    } else {
        state.metadata
    };
    HookStamps {
        selection,
        model_group: bucket.values.model_group,
    }
}
