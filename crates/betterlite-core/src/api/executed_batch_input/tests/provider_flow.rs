use super::support::{Fixture, body, locked};

use super::super::provider::{executed_provider_of, provider_of};
use super::super::service::ExecutedBatchInputError;

#[test]
fn the_provider_set_is_the_only_gate() {
    let fixture = Fixture::new(&[], None, &[], false);
    let context = fixture.context();
    let credentials = body(r#"{"model": "openai/gpt-4o"}"#);
    assert_eq!(
        provider_of(credentials.get("model"), &context).as_deref(),
        Some("openai")
    );
    assert_eq!(executed_provider_of(&credentials, &context), None);
}

#[test]
fn the_provider_decision_probes_the_files_api() {
    let fixture = Fixture::new(
        &[("HOSTED_VLLM_API_BASE", "http://vllm.test/v1")],
        None,
        &[true, false],
        false,
    );
    let credentials = body(r#"{"model": "hosted_vllm/llama"}"#);
    assert_eq!(
        fixture.provider_for(&credentials).as_deref(),
        Some("hosted_vllm")
    );
    assert_eq!(fixture.provider_for(&credentials), None);
    let expected = (
        "http://vllm.test/v1".to_owned(),
        Some("fake-api-key".to_owned()),
    );
    assert_eq!(
        locked(&fixture.probe.seen).clone(),
        vec![expected.clone(), expected]
    );
}

#[test]
fn a_model_without_an_executed_provider_is_not_probed() {
    let fixture = Fixture::new(&[], None, &[true], false);
    let credentials = body(r#"{"model": "openai/gpt-4o"}"#);
    assert_eq!(fixture.provider_for(&credentials), None);
    assert!(locked(&fixture.probe.seen).is_empty());
}

#[test]
fn an_upstream_without_a_base_is_not_probed() {
    let fixture = Fixture::new(&[], None, &[true], false);
    let credentials = body(r#"{"model": "hosted_vllm/llama"}"#);
    assert_eq!(fixture.provider_for(&credentials), None);
    assert!(locked(&fixture.probe.seen).is_empty());
}

#[test]
fn upstream_carries_the_resolved_base_and_key() {
    let fixture = Fixture::new(
        &[("HOSTED_VLLM_API_BASE", "http://vllm.test/v1")],
        None,
        &[],
        false,
    );
    let credentials = body(r#"{"model": "hosted_vllm/llama"}"#);
    let upstream = fixture
        .upstream(&credentials, "hosted_vllm")
        .expect("the base resolves");
    assert_eq!(upstream.api_base, "http://vllm.test/v1");
    assert_eq!(upstream.api_key.as_deref(), Some("fake-api-key"));
}

#[test]
fn upstream_credentials_beat_the_environment() {
    let fixture = Fixture::new(
        &[
            ("HOSTED_VLLM_API_BASE", "http://env.test/v1"),
            ("HOSTED_VLLM_API_KEY", "env-key"),
        ],
        None,
        &[],
        false,
    );
    let credentials = body(
        r#"{"model": "hosted_vllm/llama", "api_base": "http://explicit.test/v1", "api_key": "caller-key"}"#,
    );
    let upstream = fixture
        .upstream(&credentials, "hosted_vllm")
        .expect("the explicit base resolves");
    assert_eq!(upstream.api_base, "http://explicit.test/v1");
    assert_eq!(upstream.api_key.as_deref(), Some("caller-key"));
}

#[test]
fn upstream_without_a_base_is_absent() {
    let fixture = Fixture::new(&[], None, &[], false);
    let credentials = body(r#"{"model": "hosted_vllm/llama"}"#);
    assert!(fixture.upstream(&credentials, "hosted_vllm").is_none());
}

#[test]
fn upstream_without_a_model_is_absent() {
    let fixture = Fixture::new(&[], None, &[], false);
    let no_model = body(r#"{"api_base": "http://vllm.test/v1"}"#);
    assert!(fixture.upstream(&no_model, "hosted_vllm").is_none());
    let numeric_model = body(r#"{"model": 5, "api_base": "http://vllm.test/v1"}"#);
    assert!(fixture.upstream(&numeric_model, "hosted_vllm").is_none());
}

#[test]
fn a_non_text_base_falls_back_to_the_environment() {
    let fixture = Fixture::new(
        &[("HOSTED_VLLM_API_BASE", "http://env.test/v1")],
        None,
        &[],
        false,
    );
    let credentials = body(r#"{"model": "hosted_vllm/llama", "api_base": 5, "api_key": ["x"]}"#);
    let upstream = fixture
        .upstream(&credentials, "hosted_vllm")
        .expect("the environment base resolves");
    assert_eq!(upstream.api_base, "http://env.test/v1");
    assert_eq!(upstream.api_key.as_deref(), Some("fake-api-key"));
}

#[test]
fn resolve_provider_reads_the_routers_deployment() {
    let fixture = Fixture::new(
        &[("HOSTED_VLLM_API_BASE", "http://vllm.test/v1")],
        Some(r#"{"model": "hosted_vllm/llama"}"#),
        &[true],
        false,
    );
    let provider = fixture
        .resolve("deployment-1", Some("team-7"))
        .expect("the router answers");
    assert_eq!(provider.as_deref(), Some("hosted_vllm"));
    assert_eq!(
        locked(&fixture.source.asked).clone(),
        vec![("deployment-1".to_owned(), Some("team-7".to_owned()))]
    );
}

#[test]
fn a_missing_deployment_answers_no_provider() {
    let fixture = Fixture::new(&[], None, &[true], false);
    assert_eq!(
        fixture
            .resolve("deployment-1", None)
            .expect("the router answers"),
        None
    );
    assert!(locked(&fixture.probe.seen).is_empty());
}

#[test]
fn a_deployment_with_a_files_api_answers_no_provider() {
    let fixture = Fixture::new(
        &[("HOSTED_VLLM_API_BASE", "http://vllm.test/v1")],
        Some(r#"{"model": "hosted_vllm/llama"}"#),
        &[false],
        false,
    );
    assert_eq!(
        fixture
            .resolve("deployment-1", None)
            .expect("the router answers"),
        None
    );
}

#[test]
fn a_failed_router_lookup_is_a_credential_error() {
    let fixture = Fixture::new(&[], None, &[], true);
    let error = fixture
        .resolve("deployment-1", None)
        .expect_err("the scripted source fails");
    assert!(matches!(error, ExecutedBatchInputError::Credentials { .. }));
    assert!(error.to_string().contains("deployment-1"));
}
