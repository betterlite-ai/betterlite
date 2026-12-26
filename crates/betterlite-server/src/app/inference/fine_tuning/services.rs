use std::sync::Arc;

use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancel;
use betterlite_core::api::fine_tuning_create::service::FineTuningCreate;
use betterlite_core::api::fine_tuning_create::{CreateFineTuningJobCall, FineTuningCreateError};
use betterlite_core::api::fine_tuning_read::service::FineTuningRead;
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_openai::fine_tuning::job::FineTuneJob;
use betterlite_provider::api::fine_tuning_dispatch::error::FineTuningDispatchError;
use betterlite_provider::api::fine_tuning_dispatch::send::{CreateDispatch, WireDispatch};
use betterlite_provider::api::fine_tuning_dispatch::vertex::VertexTuning;

use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

// The proxy's fine-tuning SDK calls over one provider dispatch, which the router executors and the SDK ports share.
pub struct TuningServices {
    // its dispatch holds no integrations; each create runs over a copy that carries the call's own list
    pub create: FineTuningCreate<CreateDispatch>,
    pub read: FineTuningRead<WireDispatch>,
    pub cancel: FineTuningCancel<WireDispatch>,
}

impl TuningServices {
    #[must_use]
    pub fn new(state: &ServerState) -> Self {
        let shared = &state.shared;
        let settings = state.config.sections.resource_sdk_settings.clone();
        let wire = WireDispatch {
            client: shared.client.clone(),
        };
        let vertex = VertexTuning {
            cache: Arc::new(vertex_credential_cache(state)),
            catalog: Arc::clone(&shared.model_cost.load().catalog),
        };
        Self {
            create: FineTuningCreate {
                dispatch: CreateDispatch {
                    inner: wire.clone(),
                    vertex,
                    integrations: None,
                },
                settings: ResourceSdkSettings::from(&settings),
                secrets: shared.live_secrets.clone(),
            },
            read: FineTuningRead {
                dispatch: wire.clone(),
                settings: settings.clone(),
                secrets: shared.live_secrets.clone(),
            },
            cancel: FineTuningCancel {
                dispatch: wire,
                settings,
                secrets: shared.live_secrets.clone(),
            },
        }
    }

    // acreate_fine_tuning_job: the core record refuses the loose list[str], so the integrations ride on the dispatch instead
    pub async fn create_job(
        &self,
        call: &CreateFineTuningJobCall,
    ) -> Result<FineTuneJob, FineTuningCreateError<FineTuningDispatchError>> {
        let service = FineTuningCreate {
            dispatch: CreateDispatch {
                integrations: call.integrations.clone(),
                ..self.create.dispatch.clone()
            },
            settings: self.create.settings.clone(),
            secrets: self.create.secrets.clone(),
        };
        let mut request = call.clone();
        request.integrations = None;
        service.create(&request).await
    }
}
