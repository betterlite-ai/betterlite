use std::borrow::Borrow;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::tags_from_request_body;
use betterlite_core::api::response_id_codecs::response::get_model_id_from_response_id;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::response_retrieval::{
    PolicyRouterView, RetrievalAuth, RetrievalData, RetrievalDependencies, RetrievalRequest,
    attach_retrieval_pipelines,
};
use serde::Deserialize;
use serde_json::Error as JsonError;

use crate::pre_call::key::PreCallKey;
use crate::pre_call::ports::RetrievalPipelines;
use crate::router_views::RouterViews;

// attach_post_call_pipelines_to_retrieval over the live registries, locked for the one synchronous attach
pub(super) struct RetrievalAttach {
    pub(super) views: Arc<RouterViews>,
    pub(super) policies: Arc<Mutex<PolicyRegistry>>,
    pub(super) attachments: Arc<Mutex<AttachmentRegistry>>,
}

// LiteLLM reads team_alias and key_alias off the key only when they are strings
#[derive(Deserialize)]
struct KeyAliases {
    #[serde(default)]
    team_alias: Option<String>,
    #[serde(default)]
    key_alias: Option<String>,
}

#[async_trait]
impl<K> RetrievalPipelines<K> for RetrievalAttach
where
    K: PreCallKey + Borrow<UserAPIKeyAuth>,
{
    async fn attach(&self, data: &mut JsonMap, key: &K) {
        if let Err(error) = self.attach_to(data, key.borrow()) {
            tracing::warn!(%error, "the retrieval's request data does not carry the policy pipelines");
        }
    }
}

impl RetrievalAttach {
    fn attach_to(&self, data: &mut JsonMap, auth: &UserAPIKeyAuth) -> Result<(), JsonError> {
        let aliases: KeyAliases = serde_json::to_value(auth).and_then(serde_json::from_value)?;
        let body: RequestData = serde_json::from_value(JsonValue::Object(data.clone()))?;
        let mut retrieval: RetrievalData = serde_json::from_value(JsonValue::Object(data.clone()))?;
        let view = self.views.current();
        let request = RetrievalRequest {
            auth: RetrievalAuth {
                team_alias: aliases.team_alias.as_deref(),
                key_alias: aliases.key_alias.as_deref(),
            },
            tags: tags_from_request_body(&body),
        };
        let policies = self.policies.lock().unwrap_or_else(PoisonError::into_inner);
        let attachments = self
            .attachments
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let deps = RetrievalDependencies {
            registry: &policies,
            attachments: &attachments,
            router: view
                .as_ref()
                .map(|current| -> &dyn PolicyRouterView { current }),
            model_id_from_response_id: &get_model_id_from_response_id,
        };
        attach_retrieval_pipelines(&mut retrieval, &request, &deps);
        drop(attachments);
        drop(policies);
        *data = serde_json::from_value(serde_json::to_value(&retrieval)?)?;
        Ok(())
    }
}
