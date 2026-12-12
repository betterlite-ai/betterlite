#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_prompts::arguments::json::{Json, Object};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use super::error::{StudioBindingError, UnbuiltOperation};
use super::headers::header_map;
use super::image::{
    ImageEditRequest, ImageGenerationRequest, MimeOf, NativeImageCall, StudioImageEdit,
    StudioImageGeneration,
};

const PNG: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
const JPEG: [u8; 3] = [0xff, 0xd8, 0xff];
const GIF: &[u8] = b"GIF89a";

struct Edit;

impl StudioImageEdit for Edit {
    fn edit_with_reader(
        &self,
        request: &ImageEditRequest,
        mime_of: MimeOf<'_>,
    ) -> Result<NativeImageCall, StudioBindingError> {
        let mut headers = BTreeMap::new();
        for (index, image) in request.images.iter().enumerate() {
            headers.insert(format!("image/{index}"), SecretString::from(mime_of(image)));
        }
        Ok(NativeImageCall {
            url: request.model.clone(),
            headers,
            body: Vec::new(),
        })
    }
}

struct Generation;

impl StudioImageGeneration for Generation {
    fn generate(
        &self,
        request: &ImageGenerationRequest,
    ) -> Result<NativeImageCall, StudioBindingError> {
        Ok(NativeImageCall {
            url: format!("{}/{}", request.model, request.prompt),
            headers: BTreeMap::new(),
            body: serde_json::to_vec(&request.optional_params)
                .map_err(|source| StudioBindingError::Encode { source })?,
        })
    }
}

// The injected reader is B1120's, and every request image is read through it in order.
#[test]
fn an_edit_reads_every_image_through_the_injected_mime_reader() {
    let request = ImageEditRequest {
        model: String::from("gemini-2.5-flash-image"),
        prompt: Some(String::from("add a hat")),
        images: vec![
            PNG.to_vec(),
            JPEG.to_vec(),
            GIF.to_vec(),
            b"not an image".to_vec(),
        ],
        optional_params: Object::new(),
        api_key: None,
        api_base: None,
    };
    let call = Edit.edit(&request).unwrap();
    assert_eq!(call.headers["image/0"].expose_secret(), "image/png");
    assert_eq!(call.headers["image/1"].expose_secret(), "image/jpeg");
    assert_eq!(call.headers["image/2"].expose_secret(), "image/gif");
    assert_eq!(call.headers["image/3"].expose_secret(), "image/png");
}

#[test]
fn a_generation_call_carries_the_leaf_wire_request() {
    let request = ImageGenerationRequest {
        model: String::from("imagen-4.0-generate-001"),
        prompt: String::from("a lighthouse"),
        optional_params: Object::from([(
            String::from("sampleCount"),
            Json::Number(Number::from(2_u32)),
        )]),
        api_key: None,
        api_base: None,
        image_size_support: None,
    };
    let call = Generation.generate(&request).unwrap();
    assert_eq!(call.url, "imagen-4.0-generate-001/a lighthouse");
    assert_eq!(
        serde_json::from_slice::<Object>(&call.body).unwrap(),
        Object::from([(
            String::from("sampleCount"),
            Json::Number(Number::from(2_u32)),
        )])
    );
}

// The transport map keeps the leaf's text and marks only the credential header sensitive.
#[test]
fn the_transport_map_marks_only_the_key_sensitive() {
    let headers = BTreeMap::from([
        (
            String::from("x-goog-api-key"),
            SecretString::from("studio-key"),
        ),
        (
            String::from("api-revision"),
            SecretString::from("2026-05-20"),
        ),
    ]);
    let mapped = header_map(&headers).expect("the transport map builds");
    let key = mapped.get("x-goog-api-key").expect("the key header");
    assert_eq!(key.to_str().expect("the key text"), "studio-key");
    assert!(key.is_sensitive());
    let revision = mapped.get("api-revision").expect("the revision header");
    assert!(!revision.is_sensitive());
}

// B087 installs the Gemini file arm and B1067 File Search; until then each names itself as not built.
#[test]
fn deferred_file_operations_answer_not_built() {
    assert_eq!(
        UnbuiltOperation::Files.error().to_string(),
        "the files operation is not built yet for the gemini provider"
    );
    assert_eq!(
        UnbuiltOperation::FileSearch.error().to_string(),
        "the file search operation is not built yet for the gemini provider"
    );
}
