#![cfg(test)]

use super::{Input, OutboundRequest, Session, body, headers};
use crate::moderation::session::TextSession;
use crate::responses::tool_calls::NativeToolCalls;
use http::{Method, Request, header::CONTENT_TYPE};
use std::str::from_utf8;

fn moderation(custom: &str) -> Request<Vec<u8>> {
    let config = r#"{"environment":{"OPENAI_API_KEY":"sk-test"}}"#;
    let tools = NativeToolCalls::new().unwrap();
    let mut state = Session::build(config, tools.cache).unwrap();
    state
        .environment
        .insert("OPENAI_CUSTOM_HEADERS".to_owned(), custom.to_owned());
    let deployment = TextSession::build(config)
        .unwrap()
        .moderation_deployment("omni-moderation-latest", None, None)
        .unwrap();
    let input = Input::parse(br#"{"input":"hi"}"#).unwrap();
    let mut fields = headers(&state, &deployment, false).unwrap();
    OutboundRequest {
        method: Method::POST,
        url: deployment.endpoint_for("moderations").unwrap(),
        query: Vec::new(),
        body: body(&input, &mut fields, &state).unwrap(),
        headers: fields,
        deadline: deployment.timeout,
    }
    .into_http()
    .unwrap()
}

#[test]
fn multipart_content_types() {
    let first = "multipart/form-data; Boundary=chosen; charset=UTF-8";
    let second = "multipart/form-data; boundary=chosen";
    let sent = moderation(&format!("Content-Type: {first}\ncontent-type: {second}"));
    let types = sent.headers().get_all(CONTENT_TYPE);
    assert!(types.iter().eq([first, second]));
    assert!(types.iter().all(|field| !field.is_sensitive()));
    assert_eq!(
        sent.body().as_slice(),
        b"--chosen\r\nContent-Disposition: form-data; name=\"input\"\r\n\r\nhi\r\n--chosen--\r\n"
    );
}

#[test]
fn joined_boundary_parameter() {
    let first = "multipart/form-data; BOUNDARY=first";
    let second = "multipart/form-data; boundary=second";
    let sent = moderation(&format!("Content-Type: {first}\nCONTENT-TYPE: {second}"));
    assert!(
        sent.headers()
            .get_all(CONTENT_TYPE)
            .iter()
            .eq([first, second])
    );
    assert!(sent.body().starts_with(b"--first, multipart/form-data\r\n"));
}

#[test]
fn generated_boundary() {
    let sent =
        moderation("Content-Type: multipart/form-data; Boundary=one\ncontent-type: text/plain");
    let mut types = sent.headers().get_all(CONTENT_TYPE).iter();
    let value = types.next().unwrap().to_str().unwrap();
    assert_eq!(types.next(), None);
    let boundary = value
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    assert_eq!(boundary.len(), 32);
    assert!(
        sent.body()
            .starts_with(format!("--{boundary}\r\n").as_bytes())
    );
}

#[test]
fn literal_multipart_prefix() {
    let sent = moderation(
        "Content-Type: Multipart/form-data\ncontent-type: multipart/form-data; boundary=x",
    );
    assert_eq!(sent.body().as_slice(), br#"{"input":"hi"}"#);
}

#[test]
fn literal_without_parameter() {
    let kind = "multipart/form-data; x-boundary=none";
    let sent = moderation(&format!("Content-Type: {kind}"));
    assert!(sent.headers().get_all(CONTENT_TYPE).iter().eq([kind]));
    let data = from_utf8(sent.body()).unwrap();
    let (delimiter, _) = data.split_once("\r\n").unwrap();
    assert_eq!(delimiter.strip_prefix("--").unwrap().len(), 32);
    assert!(data.ends_with(&format!("{delimiter}--\r\n")));
}
