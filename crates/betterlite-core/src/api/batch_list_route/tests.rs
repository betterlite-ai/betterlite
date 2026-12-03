#![cfg(test)]

use betterlite_models::model_registration::JsonObject;
use betterlite_openai::xai_batches::transformation::{BatchListObject, OpenAiBatchListResponse};
use rstest::rstest;

use crate::api::batch_list_route::limit::{BatchListLimitError, validate_batch_list_limit};
use crate::api::batch_list_route::page::BatchListRouteResult;
use crate::api::batch_list_route::{
    BatchListHeaders, BatchListPlan, BatchListQuery, BatchListRouteError, BatchListRouteInput,
    first_target_model, plan,
};
use crate::api::file_routing_ids::routing::decode_model_from_file_id;

const OPENAI_PAGE: &str = r#"{"object":"list","data":[{"id":"batch_abc","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1700000000,"output_file_id":"file_out","error_file_id":""}],"first_id":"batch_abc","last_id":"batch_abc","has_more":false}"#;

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the test JSON decodes")
}

fn input(data: &str) -> BatchListRouteInput {
    BatchListRouteInput {
        data: object(data),
        query: BatchListQuery::default(),
        headers: BatchListHeaders::default(),
        provider: None,
    }
}

#[rstest]
#[case::absent(None, true)]
#[case::minimum(Some(0), true)]
#[case::maximum(Some(100), true)]
#[case::below_minimum(Some(-1), false)]
#[case::above_maximum(Some(101), false)]
fn limit_bounds(#[case] limit: Option<i64>, #[case] accepted: bool) {
    assert_eq!(validate_batch_list_limit(limit).is_ok(), accepted);
}

#[test]
fn limit_failures_name_the_bound_and_the_value() {
    let below = validate_batch_list_limit(Some(-1)).expect_err("minus one is below the minimum");
    assert_eq!(
        below.to_string(),
        "Invalid 'limit': integer below minimum value. Expected a value >= 0, but got -1 instead."
    );
    assert_eq!(below.openai_code(), "integer_below_min_value");
    assert_eq!(below.limit(), -1);
    let above =
        validate_batch_list_limit(Some(101)).expect_err("one hundred one is above the maximum");
    assert_eq!(
        above.to_string(),
        "Invalid 'limit': integer above maximum value. Expected a value <= 100, but got 101 instead."
    );
    assert_eq!(above.openai_code(), "integer_above_max_value");
    assert_eq!(above.limit(), 101);
    assert_eq!(
        BatchListLimitError::BelowMinimum { limit: 5 }.openai_code(),
        "integer_below_min_value"
    );
}

#[test]
fn body_model_wins_over_query_and_header() {
    let mut request = input(r#"{"model":"body-model"}"#);
    request.query.model = Some(String::from("query-model"));
    request.headers.x_litellm_model = Some(String::from("header-model"));
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Model {
            model: String::from("body-model")
        }
    );
}

#[test]
fn null_body_model_falls_through_to_the_query() {
    let mut request = input(r#"{"model":null}"#);
    request.query.model = Some(String::from("query-model"));
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Model {
            model: String::from("query-model")
        }
    );
}

#[test]
fn header_model_is_the_last_model_source() {
    let mut request = input("{}");
    request.headers.x_litellm_model = Some(String::from("header-model"));
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Model {
            model: String::from("header-model")
        }
    );
}

#[test]
fn explicit_empty_model_is_used_as_given() {
    let request = input(r#"{"model":""}"#);
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Model {
            model: String::new()
        }
    );
}

#[test]
fn a_non_text_model_names_the_field() {
    let request = input(r#"{"model":5}"#);
    let error = plan(&request).expect_err("a number is not a model name");
    assert_eq!(error.param(), "model");
    assert_eq!(
        error,
        BatchListRouteError::FieldType {
            field: "model",
            expected: "a string"
        }
    );
}

#[test]
fn query_target_names_win_over_the_body() {
    let mut request = input(r#"{"target_model_names":"body-one,body-two"}"#);
    request.query.target_model_names = Some(String::from("query-one,query-two"));
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Target {
            model: String::from("query-one"),
            target_model_names: String::from("query-one,query-two")
        }
    );
}

#[test]
fn body_target_names_select_the_first_comma_separated_name() {
    let request = input(r#"{"target_model_names":"batch-model,other"}"#);
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Target {
            model: String::from("batch-model"),
            target_model_names: String::from("batch-model,other")
        }
    );
    assert_eq!(first_target_model("solo"), "solo");
    assert_eq!(first_target_model(","), "");
}

#[test]
fn null_target_names_fall_through_to_the_provider() {
    let request = input(r#"{"target_model_names":null}"#);
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Provider {
            provider: String::from("openai")
        }
    );
}

#[test]
fn provider_sources_keep_the_source_order() {
    let mut request = input("{}");
    request.provider = Some(String::from("path-provider"));
    request.headers.custom_llm_provider = Some(String::from("header-provider"));
    request.query.custom_llm_provider = Some(String::from("query-provider"));
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Provider {
            provider: String::from("path-provider")
        }
    );
    request.provider = None;
    request.query.provider = Some(String::from("query-provider-argument"));
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Provider {
            provider: String::from("query-provider-argument")
        }
    );
    request.query.provider = None;
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Provider {
            provider: String::from("header-provider")
        }
    );
    request.headers.custom_llm_provider = None;
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Provider {
            provider: String::from("query-provider")
        }
    );
    request.query.custom_llm_provider = None;
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Provider {
            provider: String::from("openai")
        }
    );
}

#[test]
fn the_page_from_the_sdk_keeps_the_provider_fields() {
    let parsed = serde_json::from_str(OPENAI_PAGE).expect("the page decodes");
    let result = BatchListRouteResult::from_openai_page(parsed).expect("the page converts");
    assert_eq!(result.data.len(), 1);
    assert_eq!(result.data[0].id, "batch_abc");
    assert_eq!(result.has_more, Some(false));
    assert_eq!(
        result
            .extra
            .get("first_id")
            .and_then(|value| value.as_str()),
        Some("batch_abc")
    );
    assert_eq!(
        result.extra.get("last_id").and_then(|value| value.as_str()),
        Some("batch_abc")
    );
    assert_eq!(
        result.extra.get("object").and_then(|value| value.as_str()),
        Some("list")
    );
    assert_eq!(result.object, None);
}

#[test]
fn the_model_branch_encodes_the_batch_and_file_ids() {
    let parsed = serde_json::from_str(OPENAI_PAGE).expect("the page decodes");
    let result = BatchListRouteResult::from_openai_page(parsed)
        .expect("the page converts")
        .encode_for_model("batch-model");
    let batch = &result.data[0];
    assert_ne!(batch.id, "batch_abc");
    assert!(batch.id.starts_with("batch_"));
    assert_eq!(
        decode_model_from_file_id(&batch.id),
        Some(String::from("batch-model"))
    );
    assert!(batch.input_file_id.starts_with("file-"));
    assert_eq!(
        decode_model_from_file_id(&batch.input_file_id),
        Some(String::from("batch-model"))
    );
    assert!(
        batch
            .output_file_id
            .as_deref()
            .is_some_and(|id| id.starts_with("file-"))
    );
    assert_eq!(batch.error_file_id.as_deref(), Some(""));
}

#[test]
fn a_merged_page_takes_the_first_id_once_and_the_last_id_always() {
    let first = BatchListRouteResult::from_openai_page(
        serde_json::from_str(
            r#"{"data":[{"id":"batch_one","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1}],"first_id":"batch_one","last_id":"batch_one","has_more":false}"#,
        )
        .expect("the first page decodes"),
    )
    .expect("the first page converts");
    let second = BatchListRouteResult::from_openai_page(
        serde_json::from_str(
            r#"{"data":[{"id":"batch_two","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":2}],"first_id":null,"last_id":"batch_two","has_more":true}"#,
        )
        .expect("the second page decodes"),
    )
    .expect("the second page converts");
    let merged = BatchListRouteResult::merged(vec![first, second]);
    let ids: Vec<&str> = merged.data.iter().map(|batch| batch.id.as_str()).collect();
    assert_eq!(ids, ["batch_one", "batch_two"]);
    assert_eq!(merged.first_id, Some(Some(String::from("batch_one"))));
    assert_eq!(merged.last_id, Some(Some(String::from("batch_two"))));
    assert_eq!(merged.has_more, Some(true));
}

#[test]
fn a_later_page_fills_a_missing_first_id() {
    let first = BatchListRouteResult::from_openai_page(
        serde_json::from_str(r#"{"data":[],"has_more":false}"#).expect("the first page decodes"),
    )
    .expect("the first page converts");
    let second = BatchListRouteResult::from_openai_page(
        serde_json::from_str(
            r#"{"data":[],"first_id":"batch_two","last_id":"batch_two","has_more":false}"#,
        )
        .expect("the second page decodes"),
    )
    .expect("the second page converts");
    let merged = BatchListRouteResult::merged(vec![first, second]);
    assert_eq!(merged.first_id, Some(Some(String::from("batch_two"))));
    assert_eq!(merged.last_id, Some(Some(String::from("batch_two"))));
    assert_eq!(merged.has_more, Some(false));
}

#[test]
fn an_xai_page_carries_every_declared_field() {
    let page = OpenAiBatchListResponse {
        object: BatchListObject::List,
        data: Vec::new(),
        first_id: None,
        last_id: None,
        has_more: true,
        next_page_token: Some(String::from("token")),
    };
    let result = BatchListRouteResult::from_xai_page(page);
    assert_eq!(result.has_more, Some(true));
    assert_eq!(result.next_page_token, Some(Some(String::from("token"))));
    assert_eq!(result.first_id, Some(None));
    assert_eq!(result.last_id, Some(None));
    assert_eq!(result.object, Some(BatchListObject::List));
}

#[test]
fn an_empty_input_keeps_the_query_and_headers_default() {
    let request = BatchListRouteInput {
        data: object("{}"),
        query: BatchListQuery::default(),
        headers: BatchListHeaders::default(),
        provider: None,
    };
    assert_eq!(
        plan(&request).expect("the plan builds"),
        BatchListPlan::Provider {
            provider: String::from("openai")
        }
    );
}
