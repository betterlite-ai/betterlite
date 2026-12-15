#![cfg(test)]

use super::{body, chat, deployment};

#[test]
fn m_z_chat_sends_the_supplied_headers() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"glm-4","api_base":"https://zai.test/v1","api_key":"zai-key"}"#,
    );
    let prepared = chat(
        "zai",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two"}}"#,
        false,
    );
    assert_eq!(prepared.http.headers.get("x-body").unwrap(), "one");
    assert_eq!(prepared.http.headers.get("x-shared").unwrap(), "extra");
    assert_eq!(prepared.http.headers.get("x-extra").unwrap(), "two");
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer zai-key"
    );
    let prepared_body = body(&prepared);
    assert!(prepared_body.get("headers").is_none());
    assert!(prepared_body.get("extra_headers").is_none());
}
