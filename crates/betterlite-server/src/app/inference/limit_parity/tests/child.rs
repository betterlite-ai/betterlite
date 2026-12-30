use std::sync::Arc;

use betterlite_config::sections::rate_limit_usage::TokenRateLimitType;
use betterlite_models::call_helpers::metadata::MetadataMap;
use betterlite_models::decisions::Json;
use betterlite_rate_limit::model_descriptors::ModelDescriptorBuilder;
use betterlite_rate_limit::post_call_settlement::success_event::SuccessCallback;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::reconciliation_operations::io_token::{
    IoTokenReconciliation, IoTokenResponse,
};
use betterlite_rate_limit::reconciliation_operations::scope_targets::ScopeMetadata;
use betterlite_rate_limit::reconciliation_operations::success_event::{
    SuccessEvent, SuccessResponse,
};
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_rate_limit::usage_resolution::ResponseObject;

use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::convert::response_usage;
use crate::proxy_logging::adapters::limiter::shared::{HookShared, SharedModelGroups};
use crate::proxy_logging::adapters::limiter::tests::support::{event, payload, with_usage};

pub(super) const CALL: &str = "child-call";
const RESPONSE: &str = r#"{"usage":{"prompt_tokens":5,"completion_tokens":15,"total_tokens":20}}"#;

#[derive(Clone, Copy, Debug)]
pub(super) enum Child {
    Logger,
    ParentStash,
}

impl Child {
    pub(super) async fn charge(
        self,
        set: &LimiterHookSet<RateLimitPreCallHook>,
        slot: &RequestStashSlot,
        hash: String,
    ) {
        let mut child = with_usage(payload(Some(CALL)), Some(RESPONSE), None);
        child.metadata.user_api_key_hash = Some(hash);
        let metadata = MetadataMap::from([(
            "internal_call_origin".to_owned(),
            Json::Text("autorouter_compaction".to_owned()),
        )]);
        match self {
            Self::Logger => {
                let logged = Arc::new(event(child, metadata));
                let success = &set.callbacks.success;
                success.async_log_success_event(logged).await.unwrap();
            }
            // The logger looks up by child id. Exercise the ownership guard even when the parent slot is passed in.
            Self::ParentStash => {
                let scope = ScopeMetadata {
                    user_api_key_hash: child.metadata.user_api_key_hash,
                    user_api_key_user_id: None,
                    user_api_key_team_id: None,
                    user_api_key_org_id: None,
                    user_api_key_project_id: None,
                    user_api_key_end_user_id: None,
                    agent_id: None,
                    session_id: None,
                    trace_id: None,
                };
                let usage = response_usage(child.response.as_ref()).unwrap();
                let response = ResponseObject::Mapping(usage);
                let shared = &set.callbacks.release.shared;
                settle(shared, slot, &scope, &metadata, &response).await;
            }
        }
    }
}

async fn settle(
    shared: &HookShared,
    slot: &RequestStashSlot,
    scope: &ScopeMetadata,
    metadata: &MetadataMap,
    response: &ResponseObject,
) {
    let window_size = shared.window_size;
    let models = ModelDescriptorBuilder {
        window_size,
        resolver: Box::new(SharedModelGroups(Arc::clone(&shared.limiter.model_groups))),
    };
    let callback = SuccessCallback {
        event: SuccessEvent {
            response: SuccessResponse::Modelled(response),
            combined_usage: None,
            rate_limit_type: TokenRateLimitType::Total,
            logging: scope,
            request_metadata: metadata,
            request_user: None,
            model_group: Some("summary-chat"),
            stash: slot,
            call_id: Some(CALL),
            models: &models,
            window_size,
        },
        io: IoTokenReconciliation {
            response: IoTokenResponse::Response(response),
            combined_usage: None,
            window_size,
        },
    };
    shared.settlement().log_success_event(&callback).await;
}
