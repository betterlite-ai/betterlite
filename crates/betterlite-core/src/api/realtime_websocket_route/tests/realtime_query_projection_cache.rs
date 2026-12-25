use rstest::rstest;

use super::support::{owned_pairs, pairs};
use crate::api::realtime_contracts::transport::WebSocketScope;
use crate::api::realtime_websocket_route::{QueryTemplates, RealtimeQuery, selected_subprotocol};

fn scope(headers: &[(&str, &str)]) -> WebSocketScope {
    WebSocketScope {
        headers: owned_pairs(headers),
    }
}

// None leaves a key out, an explicit "" keeps it, and the model always comes first
#[rstest]
#[case::neither(None, None, &[][..])]
#[case::empty_model(Some(""), None, &[("model", "")][..])]
#[case::empty_intent(None, Some(""), &[("intent", "")][..])]
#[case::both(Some("a"), Some("transcription"), &[("model", "a"), ("intent", "transcription")][..])]
fn the_projection_keeps_only_the_explicit_values(
    #[case] model: Option<&str>,
    #[case] intent: Option<&str>,
    #[case] expected: &[(&str, &str)],
) {
    let templates = QueryTemplates::default();
    assert_eq!(templates.projection(model, intent), pairs(expected));
    let projected = templates.projection(model, intent);
    assert_eq!(
        projected.keys().collect::<Vec<_>>(),
        pairs(expected).keys().collect::<Vec<_>>()
    );
}

// each connection gets its own copy, so a change to one never reaches the next answer
#[test]
fn a_changed_projection_leaves_the_cached_one_alone() {
    let templates = QueryTemplates::default();
    let mut first = templates.projection(Some("a"), None);
    first.insert(String::from("guardrails"), String::from("x"));
    first.shift_remove("model");
    assert_eq!(
        templates.projection(Some("a"), None),
        pairs(&[("model", "a")])
    );
}

// once 1001 pairs went through the 1000-entry cache, the first one is rebuilt with the same values
#[test]
fn a_pair_pushed_out_of_the_cache_is_rebuilt_alike() {
    let templates = QueryTemplates::default();
    let first = templates.projection(Some("model-0"), Some("conversation"));
    let models: Vec<String> = (1_u32..=1000)
        .map(|index| format!("model-{index}"))
        .collect();
    let filled = models
        .iter()
        .filter(|model| {
            templates
                .projection(Some(model), Some("conversation"))
                .len()
                == 2
        })
        .count();
    assert_eq!(filled, 1000);
    assert_eq!(
        templates.projection(Some("model-0"), Some("conversation")),
        first
    );
}

// FastAPI binds the last value of a repeated key, decodes it, and no other key is read
#[rstest]
#[case::last_model("model=a&model=b", Some("b"), None, None)]
#[case::unrelated_keys("ignored=x&model=m&other=y", Some("m"), None, None)]
#[case::empty_model("model=", Some(""), None, None)]
#[case::bare_key("model", Some(""), None, None)]
#[case::decoded(
    "model=a%20b+c&intent=trans%2Dcription",
    Some("a b c"),
    Some("trans-cription"),
    None
)]
#[case::all_three("model=m&intent=i&guardrails=g", Some("m"), Some("i"), Some("g"))]
#[case::nothing("", None, None, None)]
fn the_query_binds_model_intent_and_guardrails(
    #[case] query: &str,
    #[case] model: Option<&str>,
    #[case] intent: Option<&str>,
    #[case] guardrails: Option<&str>,
) {
    let parsed = RealtimeQuery::parse(query);
    assert_eq!(parsed.model.as_deref(), model);
    assert_eq!(parsed.intent.as_deref(), intent);
    assert_eq!(parsed.guardrails.as_deref(), guardrails);
}

// the first nonempty trimmed offer is echoed, a credential token included; spaces and commas alone select nothing
#[rstest]
#[case::trimmed(&[("sec-websocket-protocol", " realtime, second ")][..], Some("realtime"))]
#[case::credential_first(&[("sec-websocket-protocol", "openai-insecure-api-key.sk-test, realtime")][..], Some("openai-insecure-api-key.sk-test"))]
#[case::leading_empty(&[("sec-websocket-protocol", " , realtime")][..], Some("realtime"))]
#[case::only_separators(&[("sec-websocket-protocol", "  , ")][..], None)]
#[case::empty(&[("sec-websocket-protocol", "")][..], None)]
#[case::absent(&[("authorization", "Bearer sk-test")][..], None)]
#[case::mixed_case_name(&[("Sec-WebSocket-Protocol", "realtime")][..], Some("realtime"))]
#[case::first_header(&[("sec-websocket-protocol", "first"), ("sec-websocket-protocol", "second")][..], Some("first"))]
fn the_first_offered_protocol_is_selected(
    #[case] headers: &[(&str, &str)],
    #[case] expected: Option<&str>,
) {
    assert_eq!(selected_subprotocol(&scope(headers)), expected);
}
