#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::api::container_contracts::catalog::container_endpoints;
use betterlite_openai::openai_base_config::Object;
use rstest::rstest;
use serde_json::json;

use super::plan::{ContainerCallPlan, ContainerIdDecoder, DecodedContainerId, plan_container_call};
use super::route::{ContainerRoute, ContainerRouteInput, plan_container_route};
use super::types::{ContainerCallArgs, ContainerRouteType};

// answers a fixed decode for one managed id and the plain id for every other
struct FakeDecoder {
    managed: &'static str,
    decoded: DecodedContainerId,
}

impl ContainerIdDecoder for FakeDecoder {
    fn decode(&self, container_id: &str) -> DecodedContainerId {
        if container_id == self.managed {
            return self.decoded.clone();
        }
        DecodedContainerId {
            provider: None,
            model_id: None,
            response_id: container_id.to_owned(),
        }
    }
}

fn fields(text: &str) -> Object {
    let JsonValue::Object(map) = serde_json::from_str::<JsonValue>(text).unwrap() else {
        panic!("the fixture is not an object");
    };
    map
}

fn args(text: &str) -> ContainerCallArgs {
    ContainerCallArgs {
        fields: fields(text),
        file: None,
    }
}

fn decoder(provider: Option<&str>, model_id: Option<&str>) -> FakeDecoder {
    FakeDecoder {
        managed: "cntr_managed",
        decoded: DecodedContainerId {
            provider: provider.map(str::to_owned),
            model_id: model_id.map(str::to_owned),
            response_id: String::from("cntr_upstream"),
        },
    }
}

#[rstest]
#[case::upload_file(ContainerRouteType::UploadFile, "aupload_container_file")]
#[case::list_files(ContainerRouteType::ListFiles, "alist_container_files")]
#[case::retrieve_file(ContainerRouteType::RetrieveFile, "aretrieve_container_file")]
#[case::delete_file(ContainerRouteType::DeleteFile, "adelete_container_file")]
#[case::file_content(
    ContainerRouteType::RetrieveFileContent,
    "aretrieve_container_file_content"
)]
#[case::create(ContainerRouteType::Create, "acreate_container")]
#[case::list(ContainerRouteType::List, "alist_containers")]
#[case::retrieve(ContainerRouteType::Retrieve, "aretrieve_container")]
#[case::delete(ContainerRouteType::Delete, "adelete_container")]
fn types_name_round_trips(#[case] route: ContainerRouteType, #[case] name: &str) {
    assert_eq!(route.name(), name);
    assert_eq!(ContainerRouteType::from_name(name), Some(route));
    assert!(ContainerRouteType::ALL.contains(&route));
}

#[rstest]
#[case::sync_name("create_container")]
#[case::empty("")]
#[case::padded(" alist_containers ")]
#[case::other_route("avideo_list")]
#[case::upper_case("ACREATE_CONTAINER")]
fn types_unknown_name_is_none(#[case] name: &str) {
    assert_eq!(ContainerRouteType::from_name(name), None);
}

#[test]
fn types_file_routes_match_the_catalog() {
    let mut catalog: Vec<String> = container_endpoints()
        .unwrap()
        .into_iter()
        .map(|entry| entry.async_name)
        .collect();
    catalog.sort();
    let mut files: Vec<String> = [
        ContainerRouteType::UploadFile,
        ContainerRouteType::ListFiles,
        ContainerRouteType::RetrieveFile,
        ContainerRouteType::DeleteFile,
        ContainerRouteType::RetrieveFileContent,
    ]
    .into_iter()
    .map(|route| route.name().to_owned())
    .collect();
    files.sort();
    assert_eq!(catalog, files);
    assert_eq!(ContainerRouteType::ALL.len(), 9);
}

#[rstest]
#[case::router(false, None, true, ContainerRoute::Router)]
#[case::router_with_key(true, None, true, ContainerRoute::Router)]
#[case::router_with_user_model(false, Some("gpt-4o"), true, ContainerRoute::Router)]
#[case::key_without_router(true, None, false, ContainerRoute::Direct)]
#[case::user_model_without_router(false, Some("gpt-4o"), false, ContainerRoute::Direct)]
#[case::empty_user_model(false, Some(""), false, ContainerRoute::Direct)]
#[case::nothing(false, None, false, ContainerRoute::NotFound)]
fn route_choice(
    #[case] has_api_key_or_base: bool,
    #[case] user_model: Option<&str>,
    #[case] has_router: bool,
    #[case] expected: ContainerRoute,
) {
    let input = ContainerRouteInput {
        has_api_key_or_base,
        has_user_config: false,
        user_model,
    };
    assert_eq!(plan_container_route(&input, has_router), expected);
}

// route_request runs user_config after the credential shortcut and before every router branch
#[rstest]
#[case::with_router(false, None, true, ContainerRoute::UserConfig)]
#[case::without_router(false, None, false, ContainerRoute::UserConfig)]
#[case::user_model_without_router(false, Some("gpt-4o"), false, ContainerRoute::UserConfig)]
#[case::user_model_with_router(false, Some("gpt-4o"), true, ContainerRoute::UserConfig)]
#[case::key_with_router(true, None, true, ContainerRoute::Router)]
#[case::key_without_router(true, None, false, ContainerRoute::Direct)]
fn user_config_comes_after_the_credentials_and_before_the_router(
    #[case] has_api_key_or_base: bool,
    #[case] user_model: Option<&str>,
    #[case] has_router: bool,
    #[case] expected: ContainerRoute,
) {
    let input = ContainerRouteInput {
        has_api_key_or_base,
        has_user_config: true,
        user_model,
    };
    assert_eq!(plan_container_route(&input, has_router), expected);
}

#[rstest]
#[case::absent_gets_wrapper("{}", Some("azure"), Some(json!("azure")))]
#[case::present_kept(r#"{"custom_llm_provider": "openai"}"#, Some("azure"), Some(json!("openai")))]
#[case::null_kept(r#"{"custom_llm_provider": null}"#, Some("azure"), Some(json!(null)))]
#[case::no_wrapper("{}", None, None)]
fn plan_decode_wrapper_provider(
    #[case] given: &str,
    #[case] wrapper: Option<&str>,
    #[case] expected: Option<JsonValue>,
) {
    let plan = plan_container_call(args(given), wrapper, &decoder(None, None));
    let ContainerCallPlan::Direct { args: planned } = plan else {
        panic!("a call with no id or model is direct");
    };
    assert_eq!(planned.fields.get("custom_llm_provider").cloned(), expected);
}

#[test]
fn plan_decode_replaces_the_managed_id() {
    let given = args(r#"{"container_id": "cntr_managed", "custom_llm_provider": "openai"}"#);
    let ContainerCallPlan::Direct { args: planned } =
        plan_container_call(given, None, &decoder(None, None))
    else {
        panic!("an id with no model id is direct");
    };
    assert_eq!(
        planned.fields.get("container_id"),
        Some(&json!("cntr_upstream"))
    );
    assert_eq!(
        planned.fields.get("custom_llm_provider"),
        Some(&json!("openai"))
    );
}

#[test]
fn plan_decode_keeps_a_plain_id() {
    let given = args(r#"{"container_id": "cntr_plain"}"#);
    let plan = plan_container_call(given.clone(), None, &decoder(Some("azure"), None));
    assert_eq!(plan, ContainerCallPlan::Direct { args: given });
}

#[rstest]
#[case::openai_swapped(json!("openai"), json!("azure"))]
#[case::azure_kept(json!("azure"), json!("azure"))]
#[case::other_kept(json!("bedrock"), json!("bedrock"))]
fn plan_decode_provider_swap(#[case] given: JsonValue, #[case] expected: JsonValue) {
    let mut map = fields(r#"{"container_id": "cntr_managed"}"#);
    map.insert(String::from("custom_llm_provider"), given);
    let request = ContainerCallArgs {
        fields: map,
        file: None,
    };
    let ContainerCallPlan::Direct { args: planned } =
        plan_container_call(request, None, &decoder(Some("azure"), None))
    else {
        panic!("an id with no model id is direct");
    };
    assert_eq!(planned.fields.get("custom_llm_provider"), Some(&expected));
}

#[test]
fn plan_decode_empty_provider_is_not_swapped() {
    let given = args(r#"{"container_id": "cntr_managed", "custom_llm_provider": "openai"}"#);
    let ContainerCallPlan::Direct { args: planned } =
        plan_container_call(given, None, &decoder(Some(""), None))
    else {
        panic!("an id with no model id is direct");
    };
    assert_eq!(
        planned.fields.get("custom_llm_provider"),
        Some(&json!("openai"))
    );
}

#[test]
fn plan_model_from_the_decoded_id() {
    let given = args(r#"{"container_id": "cntr_managed", "model_id": "forwarded"}"#);
    let plan = plan_container_call(given, None, &decoder(None, Some("deployment-1")));
    let ContainerCallPlan::Generic {
        model,
        passthrough_on_no_deployment,
        args: planned,
    } = plan
    else {
        panic!("a decoded model id routes through the generic call");
    };
    assert_eq!(model, "deployment-1");
    assert!(!passthrough_on_no_deployment);
    assert_eq!(planned.fields.get("model"), Some(&json!("deployment-1")));
    assert_eq!(planned.fields.get("model_id"), Some(&json!("forwarded")));
    assert_eq!(
        planned.fields.get("container_id"),
        Some(&json!("cntr_upstream"))
    );
}

#[rstest]
#[case::trimmed(json!("  deployment-2 "), Some("deployment-2"))]
#[case::blank(json!("   "), None)]
#[case::empty(json!(""), None)]
#[case::not_text(json!(7_i64), None)]
fn plan_model_from_the_forwarded_id(#[case] forwarded: JsonValue, #[case] expected: Option<&str>) {
    let mut map = fields(r#"{"container_id": "cntr_plain", "model": "named"}"#);
    map.insert(String::from("model_id"), forwarded.clone());
    let request = ContainerCallArgs {
        fields: map,
        file: None,
    };
    let plan = plan_container_call(request, None, &decoder(None, None));
    match (plan, expected) {
        (
            ContainerCallPlan::Generic {
                model,
                passthrough_on_no_deployment,
                args: planned,
            },
            Some(model_id),
        ) => {
            assert_eq!(model, model_id);
            assert!(!passthrough_on_no_deployment);
            assert_eq!(planned.fields.get("model_id"), Some(&forwarded));
        }
        (
            ContainerCallPlan::Generic {
                model,
                passthrough_on_no_deployment,
                ..
            },
            None,
        ) => {
            assert_eq!(model, "named");
            assert!(passthrough_on_no_deployment);
        }
        (ContainerCallPlan::Direct { .. }, Some(_) | None) => {
            panic!("a named model never answers direct");
        }
    }
}

#[test]
fn plan_model_empty_decoded_id_uses_the_forwarded_one() {
    let given = args(r#"{"container_id": "cntr_managed", "model_id": "forwarded"}"#);
    let plan = plan_container_call(given, None, &decoder(None, Some("")));
    let ContainerCallPlan::Generic { model, .. } = plan else {
        panic!("a forwarded model id routes through the generic call");
    };
    assert_eq!(model, "forwarded");
}

#[test]
fn plan_model_requested_model_is_not_trimmed() {
    let given = args(r#"{"model": " gpt-4o "}"#);
    let plan = plan_container_call(given.clone(), None, &decoder(None, None));
    assert_eq!(
        plan,
        ContainerCallPlan::Generic {
            model: String::from(" gpt-4o "),
            passthrough_on_no_deployment: true,
            args: given,
        }
    );
}

#[rstest]
#[case::blank_model(r#"{"model": "  "}"#)]
#[case::null_model(r#"{"model": null}"#)]
#[case::no_model(r#"{"after": "cntr_1"}"#)]
#[case::id_not_text(r#"{"container_id": 5, "model_id": "forwarded"}"#)]
fn plan_model_direct(#[case] given: &str) {
    let request = args(given);
    let plan = plan_container_call(request.clone(), None, &decoder(None, Some("deployment-1")));
    assert_eq!(plan, ContainerCallPlan::Direct { args: request });
}
