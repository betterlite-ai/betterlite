use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::{ADAPTER_ID, FILE, INPUT, PROMPT, VOICE};
use crate::call_setup::RequestMap;

// One of Router's provider calls beside completion; text_completion has no attempt of its own, so its public method reads TEXT_COMPLETION directly instead of a variant here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallType {
    Embedding,
    AEmbedding,
    ImageGeneration,
    AImageGeneration,
    ATranscription,
    ASpeech,
    ARerank,
    ATextCompletion,
    AAdapterCompletion,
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
    pub(crate) const fn executor_name(self) -> &'static str {
        match self {
            Self::Embedding => "embedding",
            Self::AEmbedding => "aembedding",
            Self::ImageGeneration => "image_generation",
            Self::AImageGeneration => "aimage_generation",
            Self::ATranscription => "atranscription",
            Self::ASpeech => "aspeech",
            Self::ARerank => "arerank",
            Self::ATextCompletion => "atext_completion",
            Self::AAdapterCompletion => "aadapter_completion",
        }
    }

    pub(crate) const fn attempt_name(self) -> &'static str {
        match self {
            Self::Embedding => "_embedding",
            Self::AEmbedding => "_aembedding",
            Self::ImageGeneration => "_image_generation",
            Self::AImageGeneration => "_aimage_generation",
            Self::ATranscription => "_atranscription",
            Self::ASpeech => "_aspeech",
            Self::ARerank => "_arerank",
            Self::ATextCompletion => "_atext_completion",
            Self::AAdapterCompletion => "_aadapter_completion",
        }
    }

    // B310's update-before-fallbacks step, or only the model_group merge for these two.
    pub(crate) const fn updates_before_fallbacks(self) -> bool {
        match self {
            Self::ImageGeneration | Self::AAdapterCompletion => false,
            Self::Embedding
            | Self::AEmbedding
            | Self::AImageGeneration
            | Self::ATranscription
            | Self::ASpeech
            | Self::ARerank
            | Self::ATextCompletion => true,
        }
    }

    pub(crate) const fn sends_caching(self) -> bool {
        match self {
            Self::ASpeech => false,
            Self::Embedding
            | Self::AEmbedding
            | Self::ImageGeneration
            | Self::AImageGeneration
            | Self::ATranscription
            | Self::ARerank
            | Self::ATextCompletion
            | Self::AAdapterCompletion => true,
        }
    }

    // The blocking calls pick with the sync selection and run B364's check before the call.
    pub(crate) const fn uses_sync_selection(self) -> bool {
        match self {
            Self::Embedding | Self::ImageGeneration => true,
            Self::AEmbedding
            | Self::AImageGeneration
            | Self::ATranscription
            | Self::ASpeech
            | Self::ARerank
            | Self::ATextCompletion
            | Self::AAdapterCompletion => false,
        }
    }

    // The calls whose attempt reads data["model"]; the blocking image keeps "" and the group-keyed transcription and speech never read it.
    pub(crate) const fn reads_deployment_model(self) -> bool {
        match self {
            Self::ImageGeneration | Self::ATranscription | Self::ASpeech => false,
            Self::Embedding
            | Self::AEmbedding
            | Self::AImageGeneration
            | Self::ARerank
            | Self::ATextCompletion
            | Self::AAdapterCompletion => true,
        }
    }

    // Router._embedding alone takes the blocking client; every other call, the blocking image included, goes through Router._get_async_openai_model_client.
    pub(crate) const fn uses_sync_client(self) -> bool {
        match self {
            Self::Embedding => true,
            Self::AEmbedding
            | Self::ImageGeneration
            | Self::AImageGeneration
            | Self::ATranscription
            | Self::ASpeech
            | Self::ARerank
            | Self::ATextCompletion
            | Self::AAdapterCompletion => false,
        }
    }

    pub(crate) const fn holds_slot(self) -> bool {
        match self {
            Self::Embedding | Self::ImageGeneration | Self::ARerank => false,
            Self::AEmbedding
            | Self::AImageGeneration
            | Self::ATranscription
            | Self::ASpeech
            | Self::ATextCompletion
            | Self::AAdapterCompletion => true,
        }
    }

    // total_calls and success_calls share a bucket on every call.
    pub(crate) const fn count_key(self) -> CountKey {
        match self {
            Self::ImageGeneration => CountKey::Empty,
            Self::ASpeech | Self::ATranscription => CountKey::Group,
            Self::Embedding
            | Self::AEmbedding
            | Self::AImageGeneration
            | Self::AAdapterCompletion
            | Self::ARerank
            | Self::ATextCompletion => CountKey::Deployment,
        }
    }

    pub(crate) const fn fail_key(self) -> CountKey {
        match self {
            Self::ImageGeneration => CountKey::Empty,
            Self::AImageGeneration => CountKey::DeploymentOrGroup,
            Self::ASpeech
            | Self::ATranscription
            | Self::AAdapterCompletion
            | Self::ATextCompletion => CountKey::Group,
            Self::Embedding | Self::AEmbedding | Self::ARerank => CountKey::Deployment,
        }
    }
}
