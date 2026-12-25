use super::support::pairs;
use crate::api::realtime_http_calls::DEFAULT_TRANSCRIPTION_MODEL;
use crate::api::realtime_websocket_route::{QueryTemplates, RealtimeQuery};

// the whisper default authorizes the call but never reaches the upstream query
#[test]
fn a_transcription_intent_routes_whisper_without_a_query_model() {
    let query = RealtimeQuery::parse("intent=transcription");
    assert_eq!(query.route_model(), Some(DEFAULT_TRANSCRIPTION_MODEL));
    let templates = QueryTemplates::default();
    let projected = templates.projection(query.model.as_deref(), query.intent.as_deref());
    assert_eq!(projected, pairs(&[("intent", "transcription")]));
}

// an explicit model wins over the default for authorization and the upstream query alike
#[test]
fn an_explicit_model_is_used_with_the_transcription_intent() {
    let query = RealtimeQuery::parse("model=realtime-a&intent=transcription");
    assert_eq!(query.route_model(), Some("realtime-a"));
    let templates = QueryTemplates::default();
    let projected = templates.projection(query.model.as_deref(), query.intent.as_deref());
    assert_eq!(
        projected,
        pairs(&[("model", "realtime-a"), ("intent", "transcription")])
    );
}

// only the exact intent text stands in for the model
#[test]
fn another_intent_spelling_gets_no_default() {
    assert_eq!(
        RealtimeQuery::parse("intent=Transcription").route_model(),
        None
    );
}
