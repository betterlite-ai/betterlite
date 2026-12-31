use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::router_call_types::RouterCallType;
use strum::EnumString;

// Single-call executors and the blocking passthrough entry are outside the router's call type table.
#[derive(Clone, Copy, EnumString)]
#[strum(serialize_all = "snake_case")]
pub(super) enum AttemptCall {
    #[strum(disabled)]
    Routed(RouterCallType),
    Embedding,
    Aembedding,
    ImageGeneration,
    AimageGeneration,
    Atranscription,
    Aspeech,
    Arerank,
    TextCompletion,
    AtextCompletion,
    AadapterCompletion,
    Acompletion,
    Amoderation,
    LlmPassthroughRoute,
}

impl AttemptCall {
    pub(super) fn from_name(name: &str) -> Result<Self, CallError> {
        if let Ok(direct) = name.parse() {
            return Ok(direct);
        }
        RouterCallType::from_name(name)
            .map(Self::Routed)
            .map_err(|error| CallError::from(error.class()))
    }

    pub(super) const fn async_flag(self) -> Option<&'static str> {
        match self {
            Self::Routed(kind) => kind.async_flag(),
            Self::Aembedding => Some("aembedding"),
            Self::Acompletion | Self::AtextCompletion => Some("acompletion"),
            Self::Atranscription => Some("atranscription"),
            // Image generation sets aimg_generation in kwargs, outside the logger's async markers.
            Self::Embedding
            | Self::ImageGeneration
            | Self::AimageGeneration
            | Self::Aspeech
            | Self::Arerank
            | Self::TextCompletion
            | Self::AadapterCompletion
            | Self::Amoderation
            | Self::LlmPassthroughRoute => None,
        }
    }
}
