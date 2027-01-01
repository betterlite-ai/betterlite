use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_retrieve::ModelDeploymentList as _;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::executors::{DuplicateCallType, GenericExecutors};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Executor, Moderation};
use betterlite_sdk::router_completion::RouterCompletionParts;
use betterlite_sdk::router_completion::types::{Deployment, Picked, Selection};
use std::sync::Arc;

use crate::call_ports::batch_retrieve::ModelListAdapter;
use crate::call_ports::support::text_of;
use crate::router_source::RouterSource;

pub(super) struct ModerationAdapter {
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) parts: Arc<RouterCompletionParts>,
    pub(super) deferred: bool,
}

struct RoutedModeration {
    adapter: Arc<ModerationAdapter>,
    provider: Executor,
}

#[async_trait]
impl GenericCallExecutor for RoutedModeration {
    async fn call(&self, mut request: GenericRequest) -> Answer {
        self.adapter.prepare_moderation(&mut request).await?;
        self.provider.call(request).await
    }
}

impl ModerationAdapter {
    // Only the executor receives the authenticated caller. Defer a hooked pick until call_with hands it the full request.
    pub(super) fn executors(
        self: &Arc<Self>,
        mut entries: Vec<(String, Executor)>,
    ) -> Result<GenericExecutors, DuplicateCallType> {
        if self.deferred {
            for (name, executor) in &mut entries {
                if name == "moderation" {
                    *executor = Arc::new(RoutedModeration {
                        adapter: Arc::clone(self),
                        provider: Arc::clone(executor),
                    });
                }
            }
        }
        GenericExecutors::new(entries)
    }

    fn registered(&self, model: &str) -> Result<bool, GenericError> {
        let list = ModelListAdapter {
            source: Arc::clone(&self.source),
        };
        list.model_list(Some(model))
            .map(|rows| !rows.is_empty())
            .map_err(|error| GenericError::from(error.0.class))
    }

    async fn prepare_moderation(&self, request: &mut GenericRequest) -> Result<(), GenericError> {
        let args = &mut request.args;
        let Some(model) = text_of(args, "model") else {
            return Ok(());
        };
        if !self.registered(model)? {
            return Ok(());
        }
        let picked = self
            .select_for_caller(model, args, request.caller.as_deref())
            .await?;
        let deployment = picked.apply(args, &mut Json::Null);
        let target =
            text_of(&deployment.litellm_params, "model").ok_or_else(|| FailureCause::Argument {
                key: String::from("litellm_params.model"),
                expected: "a string",
            })?;
        args.insert(String::from("model"), Json::Text(target.to_owned()));
        self.parts
            .clients
            .update(&deployment, args)
            .map_err(|error| GenericError::from(error.class))?;
        args.extend(deployment.litellm_params);
        Ok(())
    }
}

// The eager SDK path lends select an immutable request. Its deployment carries the ceiling restoration to update.
const REQUEST_WRITES: &str = "_pre_routing_request_writes";
const EDITS: &str = "edits";
const REMOVED: &str = "removed";
#[async_trait]
impl Moderation for ModerationAdapter {
    fn before(&self, model: &str, request: &mut RequestMap) -> Result<(), GenericError> {
        self.parts
            .fallbacks
            .update(model, request)
            .map_err(|error| GenericError::from(error.class))
    }
    fn known(&self, model: &str) -> Result<bool, GenericError> {
        Ok(!self.deferred && self.registered(model)?)
    }
    async fn select(&self, model: &str, request: &RequestMap) -> Result<Deployment, GenericError> {
        let picked = self.select_for_caller(model, request, None).await?;
        let removed = picked.removed.into_iter().map(Json::Text).collect();
        let writes = RequestMap::from([
            (String::from(EDITS), Json::Object(picked.edits)),
            (String::from(REMOVED), Json::List(removed)),
        ]);
        let mut deployment = picked.deployment;
        deployment
            .model_info
            .insert(String::from(REQUEST_WRITES), Json::Object(writes));
        Ok(deployment)
    }
    async fn select_for_caller(
        &self,
        model: &str,
        request: &RequestMap,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<Picked, GenericError> {
        let selection = Selection(model, &Json::Null, None, request, caller, None);
        // Keep the text in kwargs for semantic matching. The explicit input argument would give the tier a Responses ceiling.
        self.parts
            .routing
            .select_with_input(&selection, None)
            .await
            .map_err(|failure| GenericError::from(failure.retry.error.class))
    }

    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
    ) -> Result<(), GenericError> {
        let mut picked = Picked {
            deployment: deployment.clone(),
            edits: RequestMap::new(),
            removed: Vec::new(),
        };
        let writes = picked.deployment.model_info.shift_remove(REQUEST_WRITES);
        if let Some(Json::Object(mut carried)) = writes {
            if let Some(Json::Object(edits)) = carried.shift_remove(EDITS) {
                picked.edits = edits;
            }
            if let Some(Json::List(keys)) = carried.shift_remove(REMOVED) {
                picked.removed = keys
                    .into_iter()
                    .filter_map(|key| {
                        if let Json::Text(name) = key {
                            Some(name)
                        } else {
                            None
                        }
                    })
                    .collect();
            }
        }
        let selected = picked.apply(request, &mut Json::Null);
        self.parts
            .clients
            .update(&selected, request)
            .map_err(|error| GenericError::from(error.class))
    }
}
