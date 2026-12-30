#![cfg(test)]

use super::{ChatResponse, RequestMap, Route, TextSession, cost_engine};
use betterlite_streaming::stream_chunk_shaping::records::JsonObject;
use betterlite_streaming::stream_usage_assembly::wire::Usage;

#[tokio::test]
async fn requested_model_fallback() {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let mut args: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-3.5-turbo-instruct","base_model":"missing-base","_router_text_pricing":{}}"#,
    )
    .unwrap();
    let route = Route::take(&mut args, &session).unwrap().unwrap();
    let engine = cost_engine(session.model_cost.load()).unwrap();
    let usage: Usage =
        serde_json::from_str(r#"{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}"#)
            .unwrap();
    let mut input = ChatResponse {
        id: "stream".to_owned(),
        object: "chat.completion".to_owned(),
        created: 1,
        model: "missing-reply".to_owned(),
        system_fingerprint: None,
        service_tier: None,
        choices: Vec::new(),
        usage,
        hidden_params: JsonObject::new(),
    };
    let requested = route.cost(&engine, &input).await.unwrap();
    assert_eq!(requested, "0.0000225".parse().unwrap());
    "davinci-002".clone_into(&mut input.model);
    let assembled = route.cost(&engine, &input).await.unwrap();
    assert_eq!(assembled, "0.000024".parse().unwrap());
}
