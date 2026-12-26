use std::sync::Arc;

use async_trait::async_trait;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrails::pipeline_slots::model_guardrails::merge_model_level_guardrails;
use crate::pre_call::ports::GuardrailMerge;
use crate::proxy_logging::hook_ports::deployments::RouterGuardrails;
use crate::proxy_router::handle::RouterHandle;

// _check_and_merge_model_level_guardrails on the pre-call path, which never trusts a client's model_info.id
pub(super) struct ModelGuardrailMerge {
    pub(super) router: Arc<RouterHandle>,
}

#[async_trait]
impl GuardrailMerge for ModelGuardrailMerge {
    async fn merge(&self, data: JsonMap, model_alias: Option<&str>) -> JsonMap {
        if self.router.get().is_none() {
            return data;
        }
        let deployments = RouterGuardrails {
            router: Arc::clone(&self.router),
        };
        match merge_model_level_guardrails(&data, Some(&deployments), false, model_alias) {
            Ok(merged) => merged,
            Err(error) => {
                tracing::error!(%error, "the model-level guardrails were not merged into the pre-call request data");
                data
            }
        }
    }
}
