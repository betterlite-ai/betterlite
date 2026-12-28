#![cfg(test)]

use super::protect::headers;
use super::support::guard;
use crate::prompt_security_files::log::redact_headers;

#[test]
fn sensitive_key_and_alias() {
    let guardrail = guard();
    let key = &guardrail.files.settings.api_key;
    let basic = headers(key, None).unwrap();
    assert_eq!(basic.len(), 2);
    assert_eq!(basic["APP-ID"], "sample-key");
    assert!(basic["APP-ID"].is_sensitive());
    assert_eq!(basic["content-type"], "application/json");
    assert_eq!(redact_headers(&basic)["app-id"], "REDACTED");
    assert_eq!(headers(key, Some("")).unwrap(), basic);
    let named = headers(key, Some("account")).unwrap();
    assert_eq!(named["X-LiteLLM-Key-Alias"], "account");
    drop(headers(key, Some("bad\nvalue")).unwrap_err());
}
