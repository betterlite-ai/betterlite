use std::collections::BTreeMap;

use betterlite_prompts::arguments::json::Object;
use betterlite_tokenizer::image::header::image_type;
use http::header::HeaderMap;
use secrecy::SecretString;

use crate::api::image_input_options::mime::mime_for_image_type;

use super::StudioBindingError;
use super::headers::header_map;

pub type ImageParams = Object;

// The MIME reader a B998/B999 adapter calls; core injects B1120's header sniff as this callback.
pub type MimeOf<'mime> = &'mime dyn Fn(&[u8]) -> &'static str;

// The wire request the Studio image leaves build: LiteLLM's URL, validation headers and JSON body.
#[derive(Clone, Debug)]
pub struct NativeImageCall {
    pub url: String,
    pub headers: BTreeMap<String, SecretString>,
    pub body: Vec<u8>,
}

impl NativeImageCall {
    // The transport's map; a credential header is marked sensitive so no client or log writes it out.
    pub fn header_map(&self) -> Result<HeaderMap, StudioBindingError> {
        header_map(&self.headers)
    }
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
    fn edit_with_reader(
        &self,
        request: &ImageEditRequest,
        mime_of: MimeOf<'_>,
    ) -> Result<NativeImageCall, StudioBindingError>;

    // The one place the B1120 MIME reader enters an edit: the caller cannot supply another.
    fn edit(&self, request: &ImageEditRequest) -> Result<NativeImageCall, StudioBindingError> {
        self.edit_with_reader(request, &|bytes| mime_for_image_type(image_type(bytes)))
    }
}
