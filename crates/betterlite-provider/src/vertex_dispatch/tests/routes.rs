#![cfg(test)]

use betterlite_core::vertex_completion_dispatch::Route;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatFailure, VertexEntry, VertexRejection,
};
use rstest::rstest;

use crate::vertex_dispatch::convert;
use crate::vertex_dispatch::route::select_route;

use super::call;

fn litellm(source: &str) -> Extra {
    serde_json::from_str(source).expect("litellm params")
}

fn selected(model: &str, source: &str) -> Route {
    select_route(VertexEntry::Normal, model, &litellm(source)).expect("the route")
}

// B1306 reads the deployment's base_model before every model-name route
#[test]
fn a_gemini_base_model_overrides_the_name_route() {
    assert_eq!(
        selected("claude-3-5-sonnet", r#"{"base_model": "gemini-2.0-flash"}"#),
        Route::Gemini
    );
}

#[test]
fn a_base_model_without_gemini_does_not_override() {
    assert_eq!(
        selected("text-bison", r#"{"base_model": "llama3-70b"}"#),
        Route::Legacy
    );
    assert_eq!(
        selected("gemini-2.0-flash", r#"{"base_model": null}"#),
        Route::Gemini
    );
}

#[test]
fn a_non_text_base_model_names_its_field() {
    let error = select_route(
        VertexEntry::Normal,
        "text-bison",
        &litellm(r#"{"base_model": 5}"#),
    )
    .expect_err("a numeric base_model cannot route");
    let VertexChatFailure::Rejected {
        status,
        kind,
        message,
    } = error
    else {
        panic!("a bad base_model is a rejection");
    };
    assert_eq!(status, 400);
    assert_eq!(kind, VertexRejection::Body);
    assert_eq!(message, "the base_model option must be a string");
}

// the request's own base_model reaches the router through litellm_params and wins over the deployment's
#[test]
fn a_request_base_model_routes_a_non_gemini_name_to_gemini() {
    let mut asked = call();
    asked.model = String::from("text-bison");
    asked.base_model = Some(Json::Text(String::from("text-bison")));
    asked.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"base_model":"gemini-2.5-pro"}"#,
    )
    .expect("the request parses");
    let params = convert::litellm_params(&asked).expect("the params encode");
    let route = select_route(VertexEntry::Normal, &asked.model, &params).expect("the route");
    assert_eq!(route, Route::Gemini);

    let mut deployed = call();
    deployed.model = String::from("text-bison");
    deployed.base_model = Some(Json::Text(String::from("gemini-2.0-flash")));
    let deployed_params = convert::litellm_params(&deployed).expect("the params encode");
    let deployed_route =
        select_route(VertexEntry::Normal, &deployed.model, &deployed_params).expect("the route");
    assert_eq!(deployed_route, Route::Gemini);
}

#[test]
fn agent_engine_names_route_before_the_model_names() {
    assert_eq!(
        selected("agent_engine/1234567890", "{}"),
        Route::AgentEngine
    );
}

#[test]
fn numeric_endpoint_ids_with_a_base_take_the_gemini_path() {
    assert_eq!(
        selected("1234567890", r#"{"api_base": "http://10.96.32.8"}"#),
        Route::Gemini
    );
}

#[test]
fn numeric_models_without_a_base_stay_legacy() {
    assert_eq!(selected("1234567890", "{}"), Route::Legacy);
    assert_eq!(selected("1234567890", r#"{"api_base": ""}"#), Route::Legacy);
}

#[rstest]
#[case::meta("meta/")]
#[case::deepseek("deepseek-ai")]
#[case::mistral("mistral")]
#[case::codestral("codestral")]
#[case::jamba("jamba")]
#[case::claude("claude")]
#[case::qwen("qwen")]
#[case::gpt_oss("openai/gpt-oss-")]
#[case::minimax("minimaxai/")]
#[case::moonshot("moonshotai/")]
#[case::zai("zai-org/")]
#[case::google_gemma("google/gemma-")]
fn every_partner_prefix_routes_to_partner(#[case] prefix: &str) {
    assert_eq!(selected(&format!("{prefix}model"), "{}"), Route::Partner);
}

#[test]
fn gemma_paths_route_to_gemma_but_google_gemma_to_partner() {
    assert_eq!(selected("gemma/gemma-3-12b-it", "{}"), Route::Gemma);
    assert_eq!(selected("google/gemma-3-27b-it", "{}"), Route::Partner);
}

#[test]
fn bge_names_route_to_the_legacy_handler() {
    assert_eq!(selected("bge/multilingual-e5", "{}"), Route::Legacy);
    assert_eq!(selected("BGE-large", "{}"), Route::Legacy);
    // the case-insensitive match alone sends a gemini-named model to the legacy handler
    assert_eq!(selected("gemini-bge", "{}"), Route::Legacy);
}

#[rstest]
#[case::xai("xai/grok-4.1-fast")]
#[case::openai_maas("openai/whisper-large-v3")]
fn model_garden_names_route_to_the_garden(#[case] model: &str) {
    assert_eq!(selected(model, "{}"), Route::ModelGarden);
}

#[rstest]
#[case::gemini("gemini-2.0-flash", Route::Gemini)]
#[case::text_bison("text-bison", Route::Legacy)]
#[case::chat_bison("chat-bison@002", Route::Legacy)]
fn gemini_names_and_the_rest_route_by_name(#[case] model: &str, #[case] route: Route) {
    assert_eq!(selected(model, "{}"), route);
}

// the beta entry never asks the classifier, so even an Agent Engine name stays on the Gemini path
#[test]
fn beta_always_takes_the_gemini_route() {
    let route = select_route(VertexEntry::Beta, "agent_engine/1234567890", &litellm("{}"))
        .expect("the beta route");
    assert_eq!(route, Route::Gemini);
}
