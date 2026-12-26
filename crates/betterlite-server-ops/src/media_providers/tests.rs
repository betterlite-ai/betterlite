#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_context::media_config_selection::image_edit::{
    ImageEditConfigTag, select_image_edit,
};
use betterlite_context::media_config_selection::image_generation::{
    ImageGenerationConfigTag, select_image_generation,
};
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::hosted_vllm_media::image_edit;
use betterlite_openai::image_edits::family::ImageEditFamily;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::image_edits::request::{ImageEditRequest, transform_image_edit_request};
use betterlite_openai::image_generation::call::{ImageGenerationCall, prepare_image_call};
use betterlite_openai::image_generation::wire::outbound_request;
use betterlite_openai::local_servers::xinference_image;
use betterlite_openai::openai_base_config::Object;
use secrecy::SecretString;

#[test]
fn hosted_vllm_edit() {
    let Some(ImageEditConfigTag::HostedVllm(model)) =
        select_image_edit("omni", ProviderId::HostedVllm)
    else {
        panic!("expected hosted adapter")
    };
    let environment = BTreeMap::new();
    let url = image_edit::get_complete_url(Some("http://localhost:9000"), &environment).unwrap();
    assert_eq!(url, "http://localhost:9000/v1/images/edits");
    let headers = image_edit::validate_environment(
        BTreeMap::new(),
        Some(&SecretString::from("own")),
        &environment,
    );
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer own");
    assert!(!image_edit::get_supported_openai_params().contains(&"mask"));
    let request = ImageEditRequest {
        model,
        prompt: Some("daylight".to_owned()),
        image: Some(vec![Some(ImageEditFile {
            content: b"input".to_vec(),
            name: None,
        })]),
        mask: None,
        options: ImageParams::new(),
    };
    let form = transform_image_edit_request(ImageEditFamily::OpenAi, &request).unwrap();
    assert_eq!(form.data.get("model"), Some(&Json::Text("omni".to_owned())));
    let (name, file) = form.files.first().unwrap();
    assert_eq!(name, "image[]");
    assert_eq!(file.content, b"input");
}

#[test]
fn xinference_generation() {
    let Some(ImageGenerationConfigTag::Xinference(model)) =
        select_image_generation("draw", ProviderId::Xinference)
    else {
        panic!("expected xinference")
    };
    let mut options = Object::new();
    let given = serde_json::from_str(r#"{"size":"512x512","quality":"high"}"#).unwrap();
    xinference_image::map_openai_params(&model, &given, &mut options, true).unwrap();
    let prepared = prepare_image_call(ImageGenerationCall {
        model,
        prompt: "harbour".to_owned(),
        optional_params: serde_json::from_slice(&serde_json::to_vec(&options).unwrap()).unwrap(),
        api_key: Some(SecretString::from("local")),
        api_base: Some("http://localhost:8000/v1".to_owned()),
        organization: None,
        headers: None,
        timeout: Duration::from_secs(10),
        delegate_async: true,
        now_seconds: 0,
    })
    .unwrap();
    let request = outbound_request(&prepared).unwrap();
    assert_eq!(
        request.url.as_str(),
        "http://localhost:8000/v1/images/generations"
    );
    assert_eq!(
        request.headers.get("authorization").unwrap(),
        "Bearer local"
    );
    let RequestBody::Json(body) = request.body else {
        panic!("expected JSON")
    };
    let fields: ImageParams = serde_json::from_slice(&body).unwrap();
    assert_eq!(fields.get("size"), Some(&Json::Text("512x512".to_owned())));
    assert_eq!(fields.get("model"), Some(&Json::Text("draw".to_owned())));
    assert!(!fields.contains_key("quality"));
}
