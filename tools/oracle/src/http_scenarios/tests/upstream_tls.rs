#![cfg(test)]

use serde_json::Value;

use super::support::{Harness, PlannedPeer, response};

const TLS_SCENARIO: &str = r#"kind: http_scenario
name: upstream-tls
config: |-
  model_list: []
  api_base: "{{upstream}}"
env:
  SSL_CERT_FILE: "{{upstream_ca}}"
  OTHER: "{{upstream_ca}}-kept"
steps:
  - name: point a client at the TLS side
    request:
      method: PUT
      path: "/settings?base={{upstream_https}}"
      headers:
        x-origin: "{{upstream_https}}"
      body:
        github_api_url: "{{upstream_https}}"
        nested: ["{{upstream_https}}/user/repos", "{{upstream}}"]
"#;

#[test]
fn steps_and_env_name_the_tls_side_of_the_mock() {
    let mut harness = Harness::new(TLS_SCENARIO);
    let first = PlannedPeer::new(vec![Ok(response(200, Value::Null))]);
    let requests = first.requests();
    harness.push_peer(first);
    harness.push_peer(PlannedPeer::new(vec![Ok(response(200, Value::Null))]));
    assert!(!harness.start().unwrap());
    let sent = requests.lock().unwrap();
    assert_eq!(sent[0].path, "/settings?base=https://upstream");
    assert_eq!(
        sent[0].headers.get("x-origin").map(String::as_str),
        Some("https://upstream")
    );
    assert_eq!(
        sent[0]
            .body
            .pointer("/github_api_url")
            .and_then(Value::as_str),
        Some("https://upstream")
    );
    assert_eq!(
        sent[0].body.pointer("/nested/0").and_then(Value::as_str),
        Some("https://upstream/user/repos")
    );
    // a step body keeps the plain placeholder, which only the config fills
    assert_eq!(
        sent[0].body.pointer("/nested/1").and_then(Value::as_str),
        Some("{{upstream}}")
    );
    let first_start = &harness.factory.starts()[0];
    let second_start = &harness.factory.starts()[1];
    assert_eq!(
        first_start.env.get("SSL_CERT_FILE").map(String::as_str),
        Some("/fixture/upstream-ca.pem")
    );
    assert_eq!(
        first_start.env.get("OTHER").map(String::as_str),
        Some("/fixture/upstream-ca.pem-kept")
    );
    assert_eq!(second_start.env, first_start.env);
    assert!(first_start.config.contains("api_base: \"http://upstream\""));
}
