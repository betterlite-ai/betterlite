#![cfg(test)]

use super::{Checked, Input, Invalid, OutboundRequest, Session, body, headers, transport};
use crate::moderation::session::TextSession;
use crate::responses::tool_calls::NativeToolCalls;
use http::{Method, Request, header::CONTENT_TYPE};
use rstest::rstest;
use std::str::from_utf8;

fn moderation(custom: &str) -> Checked<Request<Vec<u8>>> {
    let config = r#"{"environment":{"OPENAI_API_KEY":"sk-test"}}"#;
    let tools = NativeToolCalls::new().map_err(Invalid)?;
    let mut state = Session::build(config, tools.cache).map_err(Invalid)?;
    state
        .environment
        .insert("OPENAI_CUSTOM_HEADERS".to_owned(), custom.to_owned());
    let deployment = TextSession::build(config)
        .map_err(Invalid)?
        .moderation_deployment("omni-moderation-latest", None, None)
        .map_err(|failure| *failure.0)?;
    let input = Input::parse(br#"{"input":"hi"}"#).map_err(Invalid)?;
    let mut fields = headers(&state, &deployment, false)?;
    OutboundRequest {
        method: Method::POST,
        url: deployment.endpoint_for("moderations").map_err(Invalid)?,
        query: Vec::new(),
        body: body(&input, &mut fields, &state)?,
        headers: fields,
        deadline: deployment.timeout,
    }
    .into_http()
    .map_err(transport)
}

#[test]
fn multipart_content_types() {
    let first = "multipart/form-data; Boundary=chosen; charset=UTF-8";
    let second = "multipart/form-data; boundary=chosen";
    let sent = moderation(&format!("Content-Type: {first}\ncontent-type: {second}")).unwrap();
    let types = sent.headers().get_all(CONTENT_TYPE);
    assert!(types.iter().eq([first, second]));
    assert!(types.iter().all(|field| !field.is_sensitive()));
    assert_eq!(
        sent.body().as_slice(),
        b"--chosen\r\nContent-Disposition: form-data; name=\"input\"\r\n\r\nhi\r\n--chosen--\r\n"
    );
}

#[test]
fn later_boundary_parameter() {
    let first = "multipart/form-data; charset=UTF-8";
    let second = "multipart/form-data; boundary=chosen";
    let sent = moderation(&format!("Content-Type: {first}\ncontent-type: {second}")).unwrap();
    let types = sent.headers().get_all(CONTENT_TYPE);
    assert!(types.iter().eq([first, second]));
    assert!(sent.body().starts_with(b"--chosen\r\n"));
    assert!(sent.body().ends_with(b"\r\n--chosen--\r\n"));
}

#[rstest]
#[case::first(
    "multipart/form-data; boundary=ch\u{f6}s\u{e9}n",
    "multipart/form-data"
)]
#[case::later(
    "multipart/form-data; boundary=ok",
    "multipart/form-data; boundary=ch\u{f6}s\u{e9}n"
)]
#[case::json("application/json", "multipart/form-data; boundary=ch\u{f6}s\u{e9}n")]
fn invalid_content_type(#[case] first: &str, #[case] second: &str) {
    let custom = format!("Content-Type: {first}\ncontent-type: {second}");
    let error = moderation(&custom).unwrap_err().to_string();
    assert!(error.contains("OPENAI_CUSTOM_HEADERS"));
    assert!(error.contains("ASCII"));
    assert!(!error.contains("boundary="));
}

#[test]
fn joined_boundary_parameter() {
    let first = "multipart/form-data; BOUNDARY=first";
    let second = "multipart/form-data; boundary=second";
    let sent = moderation(&format!("Content-Type: {first}\nCONTENT-TYPE: {second}")).unwrap();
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
        moderation("Content-Type: multipart/form-data; Boundary=one\ncontent-type: text/plain")
            .unwrap();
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
    )
    .unwrap();
    assert_eq!(sent.body().as_slice(), br#"{"input":"hi"}"#);
}

#[test]
fn literal_without_parameter() {
    let kind = "multipart/form-data; x-boundary=none";
    let sent = moderation(&format!("Content-Type: {kind}")).unwrap();
    assert!(sent.headers().get_all(CONTENT_TYPE).iter().eq([kind]));
    let data = from_utf8(sent.body()).unwrap();
    let (delimiter, _) = data.split_once("\r\n").unwrap();
    assert_eq!(delimiter.strip_prefix("--").unwrap().len(), 32);
    assert!(data.ends_with(&format!("{delimiter}--\r\n")));
}
