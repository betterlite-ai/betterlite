#![cfg(test)]

use super::{
    BTreeMap, Json, OPENAI_ANSWER, OPENAI_REPLY, answering, assert_field, body, calls, generated,
    loaded, reads, recorded, sized,
};
#[tokio::test]
async fn fal_flux() {
    let serving = answering(r#"{"images":[{"url":"image","width":512}]}"#);
    let base = format!("http://{}", serving.address);
    let config = loaded("fal_ai/fal-ai/flux/dev", None, None);
    let (route, reader) = recorded(
        &config,
        &[("FAL_AI_API_KEY", "sk-fal"), ("FAL_AI_API_BASE", &base)],
    );
    let answer = generated(&route, &sized("1024x1024")).await.unwrap();
    let sent = serving.finish().unwrap();
    assert_eq!(sent.line, "POST /fal-ai/flux/dev HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: key sk-fal")
    );
    let request = body(&sent.body);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["image_size"], r#""square_hd""#);
    assert_field(&request, &["num_images"], "1");
    assert_field(
        &answer.body,
        &["data", "0", "provider_specific_fields", "width"],
        "512",
    );
    assert_eq!(reads(&reader), ["FAL_AI_API_KEY", "FAL_AI_API_BASE"]);
}

// XInferenceImageGenerationConfig keeps n, size and response_format, then the OpenAI arm posts them with the deployment key
#[tokio::test]
async fn route_xinference_deployment_posts_the_mapped_body() {
    let serving = answering(OPENAI_REPLY);
    let base = format!("http://{}/v1", serving.address);
    let route = calls(
        &loaded("xinference/test-image", Some(&base), Some("sk-xinference")),
        BTreeMap::new(),
    );
    let mut optional = sized("512x512");
    optional.insert(
        String::from("response_format"),
        Json::Text(String::from("b64_json")),
    );
    let answer = generated(&route, &optional).await.expect("the generation");
    assert_eq!(answer.body, body(OPENAI_ANSWER));
    let sent = serving.finish().expect("the request");
    assert_eq!(sent.line, "POST /v1/images/generations HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer sk-xinference"),
        "{head}"
    );
    let request = body(&sent.body);
    assert_field(&request, &["model"], r#""test-image""#);
    assert_field(&request, &["prompt"], r#""a lighthouse""#);
    assert_field(&request, &["n"], "1");
    assert_field(&request, &["size"], r#""512x512""#);
    assert_field(&request, &["response_format"], r#""b64_json""#);
}

#[tokio::test]
async fn fal_imagen() {
    let serving = answering(r#"{"images":[{"url":"https://example.test/shore.png"}]}"#);
    let base = format!("http://{}", serving.address);
    let config = loaded("fal_ai/imagen4-recraft", Some(&base), Some("sk-explicit"));
    let (route, _reader) = recorded(
        &config,
        &[
            ("FAL_AI_API_BASE", &base),
            ("FAL_AI_API_KEY", "sk-explicit"),
        ],
    );
    let result = generated(&route, &sized("1024x1024")).await.unwrap();
    assert_field(
        &result.body,
        &["data", "0", "url"],
        r#""https://example.test/shore.png""#,
    );
    let sent = serving.finish().unwrap();
    assert_eq!(sent.line, "POST /fal-ai/imagen4/preview HTTP/1.1");
}
