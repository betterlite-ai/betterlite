use super::super::target_url::{TargetUrlError, provider_target_url};

#[test]
fn provider_target_url_keeps_the_configured_base_path() {
    assert_eq!(
        provider_target_url("https://api.example.com/v1", "chat/completions").unwrap(),
        "https://api.example.com/v1/chat/completions"
    );
    assert_eq!(
        provider_target_url(
            "https://api.example.com/v1",
            "https://upstream.example.com/chat/completions"
        )
        .unwrap(),
        "https://api.example.com/v1/chat/completions"
    );
}

#[test]
fn provider_target_url_drops_the_endpoint_query_and_keeps_the_base_query() {
    assert_eq!(
        provider_target_url(
            "https://api.example.com/v1?api-version=2024-02-01",
            "/chat/completions?stream=true"
        )
        .unwrap(),
        "https://api.example.com/v1/chat/completions?api-version=2024-02-01"
    );
    assert_eq!(
        provider_target_url("https://api.example.com/v1", "/chat/completions#frag").unwrap(),
        "https://api.example.com/v1/chat/completions"
    );
}

#[test]
fn provider_target_url_stays_inside_a_base_path_that_dotdot_would_escape() {
    assert_eq!(
        provider_target_url("https://api.example.com/v1", "../../chat").unwrap(),
        "https://api.example.com/v1/"
    );
}

#[test]
fn provider_target_url_joins_a_base_without_a_path() {
    assert_eq!(
        provider_target_url("https://api.example.com", "chat/completions").unwrap(),
        "https://api.example.com/chat/completions"
    );
    assert_eq!(
        provider_target_url("https://api.example.com/v1/", "/chat/").unwrap(),
        "https://api.example.com/v1/chat/"
    );
}

#[test]
fn provider_target_url_reads_an_invalid_scheme_as_a_path() {
    assert_eq!(
        provider_target_url(
            "https://api.example.com/v1",
            "1http://upstream.example.com/chat/completions"
        )
        .unwrap(),
        "https://api.example.com/v1/1http:/upstream.example.com/chat/completions"
    );
    assert_eq!(
        provider_target_url(
            "https://api.example.com/v1",
            "http+://upstream.example.com/chat"
        )
        .unwrap(),
        "https://api.example.com/v1/chat"
    );
}

#[test]
fn provider_target_url_keeps_an_empty_endpoint_at_the_base_root() {
    assert_eq!(
        provider_target_url("https://api.example.com/v1", "").unwrap(),
        "https://api.example.com/v1/"
    );
}

#[test]
fn provider_target_url_reads_the_endpoint_the_way_httpx_does() {
    assert_eq!(
        provider_target_url("https://api.example.com/v1", "models:batch").unwrap(),
        "https://api.example.com/v1/batch"
    );
    assert_eq!(
        provider_target_url("https://api.example.com/v1", "https:/chat").unwrap(),
        "https://api.example.com/v1/chat"
    );
    assert_eq!(
        provider_target_url("https://api.example.com/v1", "//upstream.example.com/chat").unwrap(),
        "https://api.example.com/v1/chat"
    );
}

#[test]
fn provider_target_url_reads_an_invalid_endpoint_as_an_error() {
    assert!(matches!(
        provider_target_url("https://api.example.com/v1", "chat\ncompletions"),
        Err(TargetUrlError::InvalidEndpoint { .. })
    ));
}

#[test]
fn provider_target_url_decodes_and_requotes_the_endpoint_path() {
    assert_eq!(
        provider_target_url("https://api.example.com/v1", "/chat%20completions").unwrap(),
        "https://api.example.com/v1/chat%20completions"
    );
}

#[test]
fn provider_target_url_reads_an_invalid_base_as_an_error() {
    assert!(matches!(
        provider_target_url("not a url", "chat"),
        Err(TargetUrlError::InvalidBase { .. })
    ));
}
