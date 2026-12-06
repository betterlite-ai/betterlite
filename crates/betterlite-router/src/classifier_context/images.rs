use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use serde::{Deserialize, Serialize};

use crate::classifier_message_text::error::ClassifierTextError;
use crate::classifier_message_text::image::inline_image_part;

// ClassifierVisionConfig's declaration defaults: off, and one image when it is turned on
pub const DEFAULT_VISION_ENABLED: bool = false;
pub const DEFAULT_MAX_IMAGES: usize = 1;

// uses_llm_classifier in the config, resolved by the caller that owns classifier_type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassifierGate {
    CallsLlm,
    DoesNotCallLlm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisionSettings {
    pub enabled: bool,
    pub max_images: usize,
    pub model_declares_vision_support: bool,
}

impl Default for VisionSettings {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_VISION_ENABLED,
            max_images: DEFAULT_MAX_IMAGES,
            model_declares_vision_support: false,
        }
    }
}

// one image part in the chat-completions dialect the classifier call carries
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    #[serde(rename = "type")]
    pub kind: ImagePartKind,
    pub image_url: ImageUrl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImagePartKind {
    #[serde(rename = "image_url")]
    ImageUrl,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
}

// _classifier_image_parts: inline images from the newest user turn, capped by max_images
pub fn image_parts(
    messages: &[ChatMessage],
    gate: ClassifierGate,
    vision: Option<&VisionSettings>,
) -> Result<Vec<ImagePart>, ClassifierTextError> {
    if gate == ClassifierGate::DoesNotCallLlm {
        return Ok(Vec::new());
    }
    let Some(settings) = vision else {
        return Ok(Vec::new());
    };
    if !settings.enabled || !settings.model_declares_vision_support || messages.is_empty() {
        return Ok(Vec::new());
    }
    let Some(newest_user) = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
    else {
        return Ok(Vec::new());
    };
    let Some(MessageContent::Parts(parts)) = newest_user.content.as_ref() else {
        return Ok(Vec::new());
    };
    let mut found: Vec<ImagePart> = Vec::new();
    for part in parts {
        if found.len() >= settings.max_images {
            break;
        }
        if let Some(image) = inline_image_part(part)? {
            found.push(ImagePart {
                kind: ImagePartKind::ImageUrl,
                image_url: ImageUrl { url: image.url },
            });
        }
    }
    Ok(found)
}
