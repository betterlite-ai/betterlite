use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::{ADAPTER_ID, FILE, INPUT, PROMPT, VOICE};
use crate::call_setup::RequestMap;

// One of Router's provider calls beside completion: the executor name, what its public method binds, how its attempt picks and counts, and where it takes the client. text_completion reads TEXT_COMPLETION directly instead of a value here.
#[derive(Clone, Copy)]
pub(crate) struct CallType {
    pub(crate) executor: &'static str,
    pub(crate) argument: MainArgument,
    pub(crate) total: CountKey,
    pub(crate) fail: CountKey,
    pub(crate) fallback: FallbackUpdate,
    pub(crate) caching: Caching,
    pub(crate) selection: SelectionMode,
    pub(crate) deployment_model: DeploymentModel,
    pub(crate) client: ClientKind,
    pub(crate) slot: SlotHold,
}

// The main argument values a public call binds on the request, keyed as LiteLLM's kwargs literal keys them.
pub(crate) enum CallValues {
    One(&'static str, Json),
    Speech {
        input: String,
        voice: Option<String>,
    },
    None,
}

// The main argument a public call binds on the request, and the message get_available_deployment sees for it.
#[derive(Clone, Copy)]
pub(crate) enum MainArgument {
    Input,
    Prompt,
    RealPrompt,
    File,
    Speech,
    AdapterId,
    None,
}

// B310's update-before-fallbacks step, or only the model_group merge into metadata.
#[derive(Clone, Copy)]
pub(crate) enum FallbackUpdate {
    Before,
    MetadataOnly,
}

// Whether the executor arguments carry caching.
#[derive(Clone, Copy)]
pub(crate) enum Caching {
    Sent,
    Skipped,
}

// async_get_available_deployment or get_available_deployment.
#[derive(Clone, Copy)]
pub(crate) enum SelectionMode {
    Async,
    Sync,
}

// Whether the attempt reads data["model"] before it counts anything.
#[derive(Clone, Copy)]
pub(crate) enum DeploymentModel {
    Read,
    Kept,
}

// _get_client or _get_async_openai_model_client.
#[derive(Clone, Copy)]
pub(crate) enum ClientKind {
    Async,
    Sync,
}

#[derive(Clone, Copy)]
pub(crate) enum SlotHold {
    Held,
    Absent,
}

// Which counter a call reads its total, success and fail buckets from.
#[derive(Clone, Copy)]
pub(crate) enum CountKey {
    Group,
    Deployment,
    DeploymentOrGroup,
    Empty,
}

impl CountKey {
    pub(crate) const fn resolve<'name>(
        self,
        group: &'name str,
        deployment_model: Option<&'name str>,
    ) -> Option<&'name str> {
        match self {
            Self::Group => Some(group),
            Self::Deployment => deployment_model,
            Self::DeploymentOrGroup => match deployment_model {
                Some(name) => Some(name),
                None => Some(group),
            },
            Self::Empty => Some(""),
        }
    }
}

pub(crate) enum BoundArgument {
    Input(Json),
    Prompt(String),
    File(Json),
    Speech { input: String, voice: Json },
    AdapterId(String),
    None,
}

impl BoundArgument {
    // input_kwargs' bound values, each in the slot LiteLLM's dict literal gives it.
    pub(crate) fn insert(&self, args: &mut RequestMap, params: &JsonObject) {
        match self {
            Self::Input(input) => {
                args.insert(String::from(INPUT), input.clone());
            }
            Self::Prompt(prompt) => {
                args.insert(String::from(PROMPT), Json::Text(prompt.clone()));
            }
            Self::File(file) => {
                args.insert(String::from(FILE), file.clone());
            }
            Self::Speech { input, voice } => {
                args.insert(String::from(INPUT), Json::Text(input.clone()));
                let chosen = if matches!(voice, Json::Null) {
                    params.get(VOICE).cloned().unwrap_or(Json::Null)
                } else {
                    voice.clone()
                };
                args.insert(String::from(VOICE), chosen);
            }
            Self::AdapterId(adapter_id) => {
                args.insert(String::from(ADAPTER_ID), Json::Text(adapter_id.clone()));
            }
            Self::None => {}
        }
    }
}

// The model group, the deployment the caller pinned, the selection message and the kwargs left after binding.
pub(crate) struct Bound {
    pub(crate) group: String,
    pub(crate) specific: Option<String>,
    pub(crate) messages: Json,
    pub(crate) argument: BoundArgument,
    pub(crate) request: RequestMap,
}

impl CallType {
    pub(crate) const EMBEDDING: Self = Self {
        executor: "embedding",
        argument: MainArgument::Input,
        total: CountKey::Deployment,
        fail: CountKey::Deployment,
        fallback: FallbackUpdate::Before,
        caching: Caching::Sent,
        selection: SelectionMode::Sync,
        deployment_model: DeploymentModel::Read,
        client: ClientKind::Sync,
        slot: SlotHold::Absent,
    };

    pub(crate) const A_EMBEDDING: Self = Self {
        executor: "aembedding",
        argument: MainArgument::Input,
        total: CountKey::Deployment,
        fail: CountKey::Deployment,
        fallback: FallbackUpdate::Before,
        caching: Caching::Sent,
        selection: SelectionMode::Async,
        deployment_model: DeploymentModel::Read,
        client: ClientKind::Async,
        slot: SlotHold::Held,
    };

    pub(crate) const IMAGE_GENERATION: Self = Self {
        executor: "image_generation",
        argument: MainArgument::Prompt,
        total: CountKey::Empty,
        fail: CountKey::Empty,
        fallback: FallbackUpdate::MetadataOnly,
        caching: Caching::Sent,
        selection: SelectionMode::Sync,
        deployment_model: DeploymentModel::Kept,
        client: ClientKind::Async,
        slot: SlotHold::Absent,
    };

    pub(crate) const A_IMAGE_GENERATION: Self = Self {
        executor: "aimage_generation",
        argument: MainArgument::Prompt,
        total: CountKey::Deployment,
        fail: CountKey::DeploymentOrGroup,
        fallback: FallbackUpdate::Before,
        caching: Caching::Sent,
        selection: SelectionMode::Async,
        deployment_model: DeploymentModel::Read,
        client: ClientKind::Async,
        slot: SlotHold::Held,
    };

    pub(crate) const A_TRANSCRIPTION: Self = Self {
        executor: "atranscription",
        argument: MainArgument::File,
        total: CountKey::Group,
        fail: CountKey::Group,
        fallback: FallbackUpdate::Before,
        caching: Caching::Sent,
        selection: SelectionMode::Async,
        deployment_model: DeploymentModel::Kept,
        client: ClientKind::Async,
        slot: SlotHold::Held,
    };

    pub(crate) const A_SPEECH: Self = Self {
        executor: "aspeech",
        argument: MainArgument::Speech,
        total: CountKey::Group,
        fail: CountKey::Group,
        fallback: FallbackUpdate::Before,
        caching: Caching::Skipped,
        selection: SelectionMode::Async,
        deployment_model: DeploymentModel::Kept,
        client: ClientKind::Async,
        slot: SlotHold::Held,
    };

    pub(crate) const A_RERANK: Self = Self {
        executor: "arerank",
        argument: MainArgument::None,
        total: CountKey::Deployment,
        fail: CountKey::Deployment,
        fallback: FallbackUpdate::Before,
        caching: Caching::Sent,
        selection: SelectionMode::Async,
        deployment_model: DeploymentModel::Read,
        client: ClientKind::Async,
        slot: SlotHold::Absent,
    };

    pub(crate) const A_TEXT_COMPLETION: Self = Self {
        executor: "atext_completion",
        argument: MainArgument::RealPrompt,
        total: CountKey::Deployment,
        fail: CountKey::Group,
        fallback: FallbackUpdate::Before,
        caching: Caching::Sent,
        selection: SelectionMode::Async,
        deployment_model: DeploymentModel::Read,
        client: ClientKind::Async,
        slot: SlotHold::Held,
    };

    pub(crate) const A_ADAPTER_COMPLETION: Self = Self {
        executor: "aadapter_completion",
        argument: MainArgument::AdapterId,
        total: CountKey::Deployment,
        fail: CountKey::Group,
        fallback: FallbackUpdate::MetadataOnly,
        caching: Caching::Sent,
        selection: SelectionMode::Async,
        deployment_model: DeploymentModel::Read,
        client: ClientKind::Async,
        slot: SlotHold::Held,
    };
}
