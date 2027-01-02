#![cfg(test)]

use std::time::Duration;

use betterlite_config::sections::prompt_cache_accounting::{CacheTtl, Settings};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::{Extra, Json};
use betterlite_router_ports::call_ports::MessagesDispatcher as _;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rstest::rstest;

use super::MessagesCore;

const ENABLED: &str =
    r#"{"environment":{},"api_key":"sk-test","prompt_caching":{"enabled":true,"ttl":"1h"}}"#;
const DISABLED: &str =
    r#"{"environment":{},"api_key":"sk-test","prompt_caching":{"enabled":false}}"#;
const MODEL: &str = "claude-sonnet-4-5";
const SYSTEM: &str = r#"[{"type":"text","text":"be brief"}]"#;
const TURNS: &str = r#"[
    {"role":"user","content":[{"type":"text","text":"question"}]},
    {"role":"assistant","content":[{"type":"text","text":"answer"}]}
]"#;

#[rstest]
#[case::one_hour(ENABLED, true, Some(CacheTtl::OneHour))]
#[case::unknown_ttl(
    r#"{"environment":{},"prompt_caching":{"enabled":true,"ttl":"10m"}}"#,
    true,
    None
)]
#[case::environment(
    r#"{"environment":{"LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING":"True","LITELLM_ANTHROPIC_PROMPT_CACHING_TTL":"5m"}}"#,
    true,
    Some(CacheTtl::FiveMinutes)
)]
#[case::empty_environment(r#"{"environment":{}}"#, false, None)]
#[case::wire_overrides_environment(
    r#"{"environment":{"LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING":"true","LITELLM_ANTHROPIC_PROMPT_CACHING_TTL":"1h"},"prompt_caching":{"enabled":false,"ttl":null}}"#,
    false,
    None
)]
fn session_cache_settings(
    #[case] wire: &str,
    #[case] enabled: bool,
    #[case] ttl: Option<CacheTtl>,
) {
    let session = MessagesCore::build(wire, SecretLookup::environment_only()).unwrap();
    assert_eq!(session.prompt_caching, Settings { enabled, ttl });
}

async fn posted(model: &str, wire: &str, forwarded: &str) -> Extra {
    let session = MessagesCore::build(wire, SecretLookup::environment_only()).unwrap();
    let server = serve(
        reply("200 OK", &[], r#"{"type":"message"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let address = server.address;
    let payload = format!(
        r#"{{
            "request":{{
                "model":"{model}",
                "messages":{TURNS},
                "system":{SYSTEM},
                "max_tokens":16,
                "api_base":"http://{address}"
            }},
            "forwarded":{forwarded}
        }}"#
    );
    session.messages(&payload).await.unwrap();
    let request = server.finish().unwrap();
    assert_eq!(request.line, "POST /v1/messages HTTP/1.1");
    serde_json::from_str(&request.body).unwrap()
}

#[rstest]
#[case::catalog(MODEL)]
#[case::family_fallback("claude-sonnet-4-7")]
#[tokio::test]
async fn wire_enables_system_and_last_turn_on_the_provider_request(#[case] model: &str) {
    let body = posted(model, ENABLED, "{}").await;
    let system: Json = serde_json::from_str(
        r#"[{"type":"text","text":"be brief","cache_control":{"type":"ephemeral","ttl":"1h"}}]"#,
    )
    .unwrap();
    let turns: Json = serde_json::from_str(
        r#"[
            {"role":"user","content":[{"type":"text","text":"question"}]},
            {"role":"assistant","content":[{"type":"text","text":"answer","cache_control":{"type":"ephemeral","ttl":"1h"}}]}
        ]"#,
    ).unwrap();
    assert_eq!(body.get("model"), Some(&Json::Text(model.to_owned())));
    assert_eq!(body.get("system"), Some(&system));
    assert_eq!(body.get("messages"), Some(&turns));
    assert!(!body.contains_key("prompt_caching"));
}

#[tokio::test]
async fn forwarded_point_marks_only_the_user_on_the_provider_request() {
    let forwarded = r#"{"cache_control_injection_points":[{"location":"message","role":"user"}]}"#;
    let body = posted(MODEL, DISABLED, forwarded).await;
    let turns: Json = serde_json::from_str(
        r#"[
            {"role":"user","content":[{"type":"text","text":"question","cache_control":{"type":"ephemeral"}}]},
            {"role":"assistant","content":[{"type":"text","text":"answer"}]}
        ]"#,
    ).unwrap();
    assert_eq!(body.get("messages"), Some(&turns));
    assert_eq!(
        body.get("system"),
        Some(&serde_json::from_str::<Json>(SYSTEM).unwrap())
    );
    assert!(!body.contains_key("cache_control_injection_points"));
}

#[tokio::test]
async fn unmatched_configured_point_does_not_trigger_a_second_pass() {
    let forwarded = r#"{"cache_control_injection_points":[{"location":"message","index":2}]}"#;
    let body = posted(MODEL, ENABLED, forwarded).await;
    assert_eq!(
        body.get("messages"),
        Some(&serde_json::from_str::<Json>(TURNS).unwrap())
    );
    assert_eq!(
        body.get("system"),
        Some(&serde_json::from_str::<Json>(SYSTEM).unwrap())
    );
    assert!(!body.contains_key("cache_control_injection_points"));
}

#[tokio::test]
async fn router_dispatch_uses_environment_defaults() {
    let wire = r#"{"environment":{
        "ANTHROPIC_API_KEY":"sk-test",
        "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING":"TRUE",
        "LITELLM_ANTHROPIC_PROMPT_CACHING_TTL":"5m"
    }}"#;
    let session = MessagesCore::build(wire, SecretLookup::environment_only()).unwrap();
    let server = serve(
        reply("200 OK", &[], r#"{"type":"message"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let address = server.address;
    let payload = format!(
        r#"{{
            "request":{{
                "model":"claude-sonnet-4-5",
                "messages":[{{"role":"user","content":"hi"}}],
                "max_tokens":16,
                "api_base":"http://{address}"
            }},
            "forwarded":{{"enable_prompt_caching":false}}
        }}"#
    );
    session
        .dispatch(serde_json::from_str(&payload).unwrap())
        .await
        .unwrap();
    let body: Extra = serde_json::from_str(&server.finish().unwrap().body).unwrap();
    let turns: Json = serde_json::from_str(
        r#"[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral","ttl":"5m"}}]}]"#,
    ).unwrap();
    assert_eq!(body.get("messages"), Some(&turns));
    assert!(!body.contains_key("enable_prompt_caching"));
}
