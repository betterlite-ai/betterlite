use std::collections::BTreeMap;

use betterlite_prompts::arguments::json::Object;
use betterlite_tokenizer::image::header::image_type;
use secrecy::SecretString;

use crate::api::image_input_options::mime::mime_for_image_type;

use super::StudioBindingError;

pub type ImageParams = Object;

// The MIME reader a B998/B999 adapter calls; core injects B1120's header sniff as this callback.
pub type MimeOf<'mime> = &'mime dyn Fn(&[u8]) -> &'static str;

// The wire request the Studio image leaves build: LiteLLM's URL, validation headers and JSON body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeImageCall {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct ImageGenerationRequest {
    pub model: String,
    pub prompt: String,
    pub optional_params: ImageParams,
    // the explicit api_key the caller passed, before GEMINI_API_KEY
    pub api_key: Option<SecretString>,
    // the explicit api_base, before GEMINI_API_BASE
    pub api_base: Option<String>,
    // litellm.get_model_info(model)["supports_image_size"], which B998 reads from the catalog
    pub image_size_support: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct ImageEditRequest {
    pub model: String,
    pub prompt: Option<String>,
    pub images: Vec<Vec<u8>>,
    pub optional_params: ImageParams,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
}

// B998/B1350's generation call, composed from the leaf's own parameter map, validation and URL.
pub trait StudioImageGeneration {
    fn generate(
        &self,
        request: &ImageGenerationRequest,
    ) -> Result<NativeImageCall, StudioBindingError>;
}

// B999/B1351's edit call; the adapter receives the MIME reader rather than choosing one itself.
pub trait StudioImageEdit {
    fn edit(
        &self,
        request: &ImageEditRequest,
        mime_of: MimeOf<'_>,
    ) -> Result<NativeImageCall, StudioBindingError>;
}

pub fn generate(
    adapter: &dyn StudioImageGeneration,
    request: &ImageGenerationRequest,
) -> Result<NativeImageCall, StudioBindingError> {
    adapter.generate(request)
}

// The one place the B1120 MIME reader enters an edit: the caller cannot supply another.
pub fn edit(
    adapter: &dyn StudioImageEdit,
    request: &ImageEditRequest,
) -> Result<NativeImageCall, StudioBindingError> {
    adapter.edit(request, &mime_for_bytes)
}

// B1120's header sniff, read over the whole slice as B999's inline-image part does.
#[must_use]
pub fn mime_for_bytes(bytes: &[u8]) -> &'static str {
    mime_for_image_type(image_type(bytes))
}
