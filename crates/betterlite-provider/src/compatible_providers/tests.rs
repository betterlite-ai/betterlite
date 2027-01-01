#![cfg(test)]

use super::Compatible;
use crate::operation::{ChatOperation, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedKind, PreparedRequest};
use crate::provider::Adapter as _;
use betterlite_models::controls::{control_options::ControlOptions, json_value::JsonValue};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use indexmap::IndexMap;
use rstest::rstest;
use std::collections::BTreeSet;

#[rstest]
#[case::publicai("publicai", "max_tokens")]
#[case::baseten("baseten", "max_tokens")]
#[case::cerebras("cerebras", "max_tokens")]
#[case::deepinfra("deepinfra", "max_tokens")]
#[case::featherless("featherless_ai", "max_tokens")]
#[case::gradient("gradient_ai", "max_completion_tokens")]
fn chat_binding_uses_the_selected_parameter_policy(#[case] slug: &str, #[case] limit: &str) {
    let body = prepared_body(slug, r#"{"max_completion_tokens":16}"#);
    assert_eq!(
        body.get(limit),
        Some(&JsonValue::Number(serde_json::Number::from(16_u64)))
    );
    assert_eq!(
        body.contains_key("max_completion_tokens"),
        limit == "max_completion_tokens"
    );
}

#[test]
fn deepseek_binding_maps_reasoning_and_collapses_content() {
    let body = prepared_body("deepseek", r#"{"reasoning_effort":"high"}"#);
    let expected: JsonValue = serde_json::from_str(r#"{"type":"enabled"}"#).unwrap();
    assert_eq!(body.get("thinking"), Some(&expected));
    assert!(!body.contains_key("reasoning_effort"));
}

#[test]
fn json_binding_clamps_temperature() {
    let body = prepared_body("scx-ai", r#"{"temperature":2}"#);
    let maximum: JsonValue = serde_json::from_str("1.99").unwrap();
    assert_eq!(body.get("temperature"), Some(&maximum));
}

fn prepared_body(slug: &str, options: &str) -> IndexMap<String, JsonValue> {
    let mut fields: IndexMap<String, JsonValue> = serde_json::from_str(options).unwrap();
    fields.insert(
        String::from("messages"),
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap(),
    );
    let request = serde_json::from_value(serde_json::to_value(fields).unwrap()).unwrap();
    let deployment = Deployment::from_params(
        serde_json::from_str(
            r#"{"model":"gpt-4o","api_base":"https://mock.example/v1","api_key":"fixture-key"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("gpt-4o"),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Compatible::from_slug(slug)
        .unwrap()
        .prepare(
            &operation,
            &deployment,
            &CatalogCapabilities {
                chat_models: BTreeSet::new(),
                text_models: BTreeSet::new(),
            },
        )
        .unwrap();
    let PreparedRequest::Compatible(binding) = prepared else {
        panic!("expected a compatible binding")
    };
    let PreparedKind::Chat(chat) = binding.inner.kind() else {
        panic!("expected a chat request")
    };
    serde_json::from_slice(&chat.http.body).unwrap()
}

mod accept;
mod bindings;
mod bytez;
mod dispatch;
mod fim_transport;
pub(crate) mod live_credentials;
mod no_environment;
mod replies;

#[rstest]
#[case::aiml("aiml", true)]
#[case::baseten("baseten", true)]
#[case::bytez("bytez", true)]
#[case::cerebras("cerebras", true)]
#[case::clarifai("clarifai", true)]
#[case::cometapi("cometapi", true)]
#[case::compactifai("compactifai", true)]
#[case::datarobot("datarobot", true)]
#[case::deepinfra("deepinfra", true)]
#[case::deepseek("deepseek", true)]
#[case::empower("empower", true)]
#[case::featherless_ai("featherless_ai", true)]
#[case::friendliai("friendliai", true)]
#[case::galadriel("galadriel", true)]
#[case::gdc("gdc", true)]
#[case::github("github", true)]
#[case::gradient_ai("gradient_ai", true)]
#[case::heroku("heroku", true)]
#[case::hyperbolic("hyperbolic", true)]
#[case::inception("inception", true)]
#[case::lambda_ai("lambda_ai", true)]
#[case::text_completion_inception("text-completion-inception", true)]
#[case::openai_like("openai_like", true)]
#[case::publicai("publicai", true)]
#[case::helicone("helicone", true)]
#[case::veniceai("veniceai", true)]
#[case::xiaomi_mimo("xiaomi_mimo", true)]
#[case::scaleway("scaleway", true)]
#[case::synthetic("synthetic", true)]
#[case::apertis("apertis", true)]
#[case::nano_gpt("nano-gpt", true)]
#[case::poe("poe", true)]
#[case::chutes("chutes", true)]
#[case::abliteration("abliteration", true)]
#[case::llamagate("llamagate", true)]
#[case::gmi("gmi", true)]
#[case::sarvam("sarvam", true)]
#[case::assemblyai("assemblyai", true)]
#[case::charity_engine("charity_engine", true)]
#[case::aihubmix("aihubmix", true)]
#[case::crusoe("crusoe", true)]
#[case::darkbloom("darkbloom", true)]
#[case::neosantara("neosantara", true)]
#[case::tensormesh("tensormesh", true)]
#[case::parasail("parasail", true)]
#[case::libertai("libertai", true)]
#[case::empiriolabs("empiriolabs", true)]
#[case::meta("meta", true)]
#[case::cognition("cognition", true)]
#[case::cortecs("cortecs", true)]
#[case::pinstripes("pinstripes", true)]
#[case::scx_ai("scx-ai", true)]
#[case::prism("prism", true)]
#[case::sail("sail", true)]
#[case::unrelated("openai", false)]
#[case::unknown("not-a-provider", false)]
fn compatible_from_slug_binds_native_and_json_descriptors(
    #[case] slug: &str,
    #[case] supported: bool,
) {
    let selected = Compatible::from_slug(slug);
    assert_eq!(selected.is_some(), supported);
}

#[test]
fn compatible_extension_accepts_registered_hosts() {
    let selected = Compatible::from_slug("moonshot").unwrap();
    assert_eq!(selected.provider.to_string(), "moonshot");
    assert!(Compatible::from_slug("openai").is_none());
}

#[rstest]
#[case::deepseek("deepseek", "seed", true)]
#[case::deepinfra("deepinfra", "seed", false)]
#[case::cerebras("cerebras", "functions", false)]
#[case::featherless("featherless_ai", "functions", true)]
fn parameter_support_distinguishes_native_hosts(
    #[case] slug: &str,
    #[case] parameter: &str,
    #[case] supported: bool,
) {
    use super::parameters::Parameters;
    use betterlite_openai::json_provider_policy::ChatCapabilities;
    use betterlite_openai::openai_base_config::{
        ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
    };
    let parent = OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let parameters = Parameters {
        provider: slug.parse().unwrap(),
        model: "gpt-4o",
        parent: &parent,
        catalog: &catalog,
        json: None,
        capabilities: ChatCapabilities::default(),
        supports_vision: false,
    };
    assert_eq!(parameters.supported().contains(&parameter), supported);
}

#[test]
fn json_parameter_policies_keep_the_parent_list_minus_tool_params() {
    use super::parameters::Parameters;
    use betterlite_models::json_provider_registry::JSONProviderRegistry;
    use betterlite_openai::json_provider_policy::{ChatCapabilities, ChatPolicy};
    use betterlite_openai::openai_base_config::{
        ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
    };
    let parent = OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let policy = ChatPolicy {
        descriptor: JSONProviderRegistry::load()
            .get("publicai")
            .unwrap()
            .clone(),
    };
    let parameters = Parameters {
        provider: "publicai".parse().unwrap(),
        model: "gpt-4o",
        parent: &parent,
        catalog: &catalog,
        json: Some(&policy),
        capabilities: ChatCapabilities::default(),
        supports_vision: false,
    };
    let supported = parameters.supported();
    assert!(supported.contains(&"temperature"));
    assert!(!supported.contains(&"tools"));
    assert!(!supported.contains(&"reasoning_effort"));
}

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use crate::prepared::PreparedRequest;
    let target = bindings::deployment(
        "",
        &[],
        r#"{"model":"gpt-4o","api_base":"https://mock.test/v1","api_key":"fixture-key"}"#,
    );
    let request = fixture::chat("gpt-4o");
    let PreparedRequest::Compatible(binding) = fixture::prepare("empower", target, &request).await
    else {
        panic!("expected compatible call")
    };
    let PreparedRequest::Chat(sent) = *binding.inner else {
        panic!("expected chat")
    };
    fixture::wire(&sent.http.headers, &sent.http.body);
    let values: Vec<_> = sent
        .http
        .headers
        .get_all("x-scope")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, ["first", "second"]);
    assert_eq!(sent.http.headers.get_all("authorization").iter().count(), 1);
    assert!(sent.http.headers["authorization"].is_sensitive());
    assert_eq!(sent.http.headers["authorization"], "Bearer caller");
}
