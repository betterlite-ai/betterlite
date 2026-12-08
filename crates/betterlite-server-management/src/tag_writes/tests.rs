#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;

use crate::tag_writes::decode::{
    TagDecodeError, decode_tag_request, tag_delete_from_value, tag_info_from_value,
};
use crate::tag_writes::records::TagWriteResponse;
use crate::tag_writes::service::{DATABASE_NOT_CONNECTED, TagWriteService};

mod corpus;
mod postgres;
mod support;

use support::{Event, Fake, created, json, record, request, stored, updated};

fn service(fake: &Fake, router_configured: bool) -> TagWriteService<'_> {
    TagWriteService {
        store: Some(fake),
        cache: fake,
        deployments: fake,
        budget: fake,
        router_configured,
    }
}

#[tokio::test]
async fn create_writes_budget_tag_cache_and_deployment() {
    let fake = Fake::new();
    fake.with_budget("tag-budget");
    fake.with_names(&[("model-1", "gpt-4o")]);
    fake.with_deployment("gpt-4o", &["deployment-1"]);
    fake.with_params(
        "deployment-1",
        JsonData::String(String::from(
            r#"{"api_key":"encrypted-key","tags":["existing"],"model":"openai/gpt-4o"}"#,
        )),
    );
    let response = service(&fake, true)
        .create(
            &request(r#"{"name":"alpha","description":"first","models":["model-1","gpt-4o"]}"#),
            Some("writer"),
        )
        .await
        .unwrap();
    assert_create_response(&response);
    assert_create_sequence(&fake);
}

fn assert_create_response(response: &TagWriteResponse) {
    assert_eq!(response.message, "Tag alpha created successfully");
    assert_eq!(response.tag.name, "alpha");
    assert_eq!(response.tag.description.as_deref(), Some("first"));
    assert_eq!(
        response.tag.models,
        Some(vec![String::from("model-1"), String::from("gpt-4o")])
    );
    assert_eq!(
        response.tag.model_info.get("model-1").map(String::as_str),
        Some("gpt-4o")
    );
    assert_eq!(response.tag.created_at, "2026-01-01T00:00:00");
    assert_eq!(response.tag.created_by.as_deref(), Some("writer"));
}

fn assert_create_sequence(fake: &Fake) {
    let events = fake.events();
    assert_eq!(events.len(), 9);
    assert_eq!(events[0], Event::Find(String::from("alpha")));
    let Event::Budget(existing, cleared) = &events[1] else {
        panic!("the create skipped the budget handoff: {events:?}");
    };
    assert!(existing.is_none());
    assert!(!*cleared);
    let Event::ModelNames(names) = &events[2] else {
        panic!("the create did not resolve model names: {events:?}");
    };
    assert_eq!(names.as_slice(), ["model-1", "gpt-4o"]);
    assert_create_row(&events);
    assert_eq!(
        events[4],
        Event::Evict(vec![
            String::from("tag:alpha"),
            String::from("tag_registry"),
        ])
    );
    assert_eq!(events[5], Event::Deployments(String::from("model-1")));
    assert_eq!(events[6], Event::Deployments(String::from("gpt-4o")));
    assert_create_params(&events);
}

fn assert_create_row(events: &[Event]) {
    let Event::Create(data) = &events[3] else {
        panic!("the create wrote no tag row: {events:?}");
    };
    assert_eq!(
        data.get("tag_name"),
        Some(&JsonData::String(String::from("alpha")))
    );
    assert_eq!(
        data.get("description"),
        Some(&JsonData::String(String::from("first")))
    );
    assert_eq!(data.get("models"), Some(&json(r#"["model-1","gpt-4o"]"#)));
    assert_eq!(
        data.get("model_info"),
        Some(&JsonData::String(String::from(r#"{"model-1":"gpt-4o"}"#)))
    );
    assert_eq!(data.get("spend"), Some(&json("0.0")));
    assert_eq!(
        data.get("budget_id"),
        Some(&JsonData::String(String::from("tag-budget")))
    );
    assert_eq!(
        data.get("created_by"),
        Some(&JsonData::String(String::from("writer")))
    );
}

fn assert_create_params(events: &[Event]) {
    let [
        ..,
        Event::ModelParams(model_id),
        Event::StoreParams(stored_id, params),
    ] = events
    else {
        panic!("the create stored unexpected events: {events:?}");
    };
    assert_eq!(model_id, "deployment-1");
    assert_eq!(stored_id, "deployment-1");
    let JsonData::String(text) = params else {
        panic!("the stored params are JSON text");
    };
    let JsonData::Object(parsed) = json(text) else {
        panic!("the stored params are an object");
    };
    assert_eq!(
        parsed.get("api_key"),
        Some(&JsonData::String(String::from("encrypted-key")))
    );
    assert_eq!(
        parsed.get("model"),
        Some(&JsonData::String(String::from("openai/gpt-4o")))
    );
    assert_eq!(parsed.get("tags"), Some(&json(r#"["existing","alpha"]"#)));
}

#[tokio::test]
async fn create_without_a_user_leaves_created_by_null() {
    let fake = Fake::new();
    let response = service(&fake, true)
        .create(&request(r#"{"name":"alpha"}"#), None)
        .await
        .unwrap();
    assert_eq!(response.tag.created_by, None);
    assert_eq!(response.tag.models, Some(Vec::new()));
    assert!(response.tag.model_info.is_empty());
    let events = fake.events();
    let data = created(&events);
    assert_eq!(data.get("created_by"), Some(&JsonData::Null));
    assert_eq!(data.get("budget_id"), Some(&JsonData::Null));
    assert_eq!(data.get("description"), Some(&JsonData::Null));
    assert_eq!(data.get("models"), Some(&json("[]")));
}

#[tokio::test]
async fn create_stops_at_a_budget_failure() {
    let fake = Fake::new();
    fake.with_budget_error("the tag budget could not be written");
    let error = service(&fake, true)
        .create(&request(r#"{"name":"alpha","max_budget":5.0}"#), None)
        .await
        .unwrap_err();
    assert_eq!(error.detail(), "the tag budget could not be written");
    assert_eq!(
        fake.events(),
        vec![
            Event::Find(String::from("alpha")),
            Event::Budget(None, false),
        ]
    );
}

#[tokio::test]
async fn create_duplicate_is_a_server_error() {
    let fake = Fake::new();
    fake.with_tag(record("alpha"));
    let error = service(&fake, true)
        .create(&request(r#"{"name":"alpha"}"#), None)
        .await
        .unwrap_err();
    assert_eq!(error.detail(), "400: Tag alpha already exists");
    assert_eq!(fake.events(), vec![Event::Find(String::from("alpha"))]);
}

#[tokio::test]
async fn create_requires_a_database() {
    let fake = Fake::new();
    let writer = TagWriteService {
        store: None,
        cache: &fake,
        deployments: &fake,
        budget: &fake,
        router_configured: true,
    };
    let error = writer
        .create(&request(r#"{"name":"alpha"}"#), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.detail(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
    assert!(fake.events().is_empty());
}

#[tokio::test]
async fn create_requires_a_router() {
    let fake = Fake::new();
    let error = service(&fake, false)
        .create(&request(r#"{"name":"alpha"}"#), None)
        .await
        .unwrap_err();
    assert_eq!(error.detail(), CommonProxyErrors::NoLlmRouter.as_str());
    assert!(fake.events().is_empty());
}

#[tokio::test]
async fn create_ignores_model_name_lookup_failure() {
    let fake = Fake::new();
    fake.with_model_names_error();
    let response = service(&fake, true)
        .create(&request(r#"{"name":"alpha","models":["model-1"]}"#), None)
        .await
        .unwrap();
    assert!(response.tag.model_info.is_empty());
    let events = fake.events();
    assert_eq!(
        created(&events).get("model_info"),
        Some(&JsonData::String(String::from("{}")))
    );
    let [_, _, Event::ModelNames(names), ..] = events.as_slice() else {
        panic!("the create did not resolve model names: {events:?}");
    };
    assert_eq!(names.as_slice(), ["model-1"]);
}

#[tokio::test]
async fn create_reports_the_deployment_failure_after_inserting() {
    let fake = Fake::new();
    fake.with_deployment("tag-model", &["deployment-1"]);
    let error = service(&fake, true)
        .create(&request(r#"{"name":"alpha","models":["tag-model"]}"#), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.detail(),
        "500: 404: Model deployment-1 not found in database"
    );
    assert!(fake.tag("alpha").is_some());
    let events = fake.events();
    assert_eq!(events.len(), 7);
    let [
        _,
        _,
        _,
        Event::Create(_),
        Event::Evict(_),
        Event::Deployments(model),
        Event::ModelParams(model_id),
    ] = events.as_slice()
    else {
        panic!("the create issued unexpected events: {events:?}");
    };
    assert_eq!(model, "tag-model");
    assert_eq!(model_id, "deployment-1");
}

#[tokio::test]
async fn create_rejects_a_non_object_litellm_params() {
    let fake = Fake::new();
    fake.with_deployment("tag-model", &["deployment-1"]);
    fake.with_params("deployment-1", json("[]"));
    let error = service(&fake, true)
        .create(&request(r#"{"name":"alpha","models":["tag-model"]}"#), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.detail(),
        "500: the stored litellm_params is not an object"
    );
}

#[tokio::test]
async fn create_rejects_a_non_list_tags_field() {
    let fake = Fake::new();
    fake.with_deployment("tag-model", &["deployment-1"]);
    fake.with_params(
        "deployment-1",
        JsonData::Object(BTreeMap::from([(
            String::from("tags"),
            JsonData::String(String::from("alpha")),
        )])),
    );
    let error = service(&fake, true)
        .create(&request(r#"{"name":"alpha","models":["tag-model"]}"#), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.detail(),
        "500: the stored litellm_params tags is not a list"
    );
    assert_eq!(fake.events().len(), 7);
}

#[tokio::test]
async fn create_keeps_an_already_present_tag() {
    let fake = Fake::new();
    fake.with_deployment("tag-model", &["deployment-1"]);
    fake.with_params(
        "deployment-1",
        JsonData::String(String::from(r#"{"tags":["alpha"]}"#)),
    );
    service(&fake, true)
        .create(&request(r#"{"name":"alpha","models":["tag-model"]}"#), None)
        .await
        .unwrap();
    let JsonData::String(text) = stored(&fake.events()) else {
        panic!("the stored params are JSON text");
    };
    let JsonData::Object(params) = json(&text) else {
        panic!("the stored params are an object");
    };
    assert_eq!(params.get("tags"), Some(&json(r#"["alpha"]"#)));
}

#[tokio::test]
async fn update_replaces_omitted_description_and_models() {
    let fake = Fake::new();
    let mut existing = record("alpha");
    existing.description = Some(String::from("old"));
    existing.models = Some(vec![String::from("old-model")]);
    existing.budget_id = Some(String::from("budget-1"));
    fake.with_tag(existing);
    fake.with_budget("budget-1");
    let response = service(&fake, true)
        .update(&request(r#"{"name":"alpha"}"#))
        .await
        .unwrap();
    assert_eq!(response.message, "Tag alpha updated successfully");
    assert_eq!(response.tag.description, None);
    assert_eq!(response.tag.models, Some(Vec::new()));
    assert!(response.tag.model_info.is_empty());
    let events = fake.events();
    let [
        Event::Find(_),
        Event::Budget(budget, cleared),
        Event::ModelNames(names),
        Event::Update(name, data),
        Event::Evict(keys),
    ] = events.as_slice()
    else {
        panic!("the update issued unexpected events: {events:?}");
    };
    assert_eq!(budget.as_deref(), Some("budget-1"));
    assert!(!cleared);
    assert!(names.is_empty());
    assert_eq!(name, "alpha");
    assert_eq!(data.get("description"), Some(&JsonData::Null));
    assert_eq!(data.get("models"), Some(&json("[]")));
    assert_eq!(
        data.get("model_info"),
        Some(&JsonData::String(String::from("{}")))
    );
    assert!(!data.contains_key("budget_id"));
    assert_eq!(keys.as_slice(), [String::from("tag:alpha")]);
}

#[tokio::test]
async fn update_sends_the_cleared_duration_when_null() {
    let fake = Fake::new();
    fake.with_tag(record("alpha"));
    service(&fake, true)
        .update(&request(r#"{"name":"alpha","budget_duration":null}"#))
        .await
        .unwrap();
    let events = fake.events();
    let [_, Event::Budget(existing, cleared), ..] = events.as_slice() else {
        panic!("the update skipped the budget handoff: {events:?}");
    };
    assert!(existing.is_none());
    assert!(*cleared);
}

#[tokio::test]
async fn update_does_not_send_the_cleared_duration_when_omitted() {
    let fake = Fake::new();
    fake.with_tag(record("alpha"));
    service(&fake, true)
        .update(&request(r#"{"name":"alpha"}"#))
        .await
        .unwrap();
    let events = fake.events();
    let [_, Event::Budget(_, cleared), ..] = events.as_slice() else {
        panic!("the update skipped the budget handoff: {events:?}");
    };
    assert!(!cleared);
}

#[tokio::test]
async fn update_does_not_send_the_cleared_duration_for_a_value() {
    let fake = Fake::new();
    fake.with_tag(record("alpha"));
    service(&fake, true)
        .update(&request(r#"{"name":"alpha","budget_duration":"1d"}"#))
        .await
        .unwrap();
    let events = fake.events();
    let [_, Event::Budget(_, cleared), ..] = events.as_slice() else {
        panic!("the update skipped the budget handoff: {events:?}");
    };
    assert!(!cleared);
}

#[tokio::test]
async fn update_writes_a_changed_budget_id() {
    let fake = Fake::new();
    let mut existing = record("alpha");
    existing.budget_id = Some(String::from("budget-1"));
    fake.with_tag(existing);
    fake.with_budget("budget-2");
    service(&fake, true)
        .update(&request(r#"{"name":"alpha","max_budget":5.0}"#))
        .await
        .unwrap();
    let data = updated(&fake.events());
    assert_eq!(
        data.get("budget_id"),
        Some(&JsonData::String(String::from("budget-2")))
    );
}

#[tokio::test]
async fn update_clears_a_removed_budget_id() {
    let fake = Fake::new();
    let mut existing = record("alpha");
    existing.budget_id = Some(String::from("budget-1"));
    fake.with_tag(existing);
    service(&fake, true)
        .update(&request(r#"{"name":"alpha"}"#))
        .await
        .unwrap();
    let data = updated(&fake.events());
    assert_eq!(data.get("budget_id"), Some(&JsonData::Null));
}

#[tokio::test]
async fn update_missing_tag_is_a_server_error() {
    let fake = Fake::new();
    let error = service(&fake, true)
        .update(&request(r#"{"name":"alpha"}"#))
        .await
        .unwrap_err();
    assert_eq!(error.detail(), "404: Tag alpha not found");
    assert_eq!(fake.events(), vec![Event::Find(String::from("alpha"))]);
}

#[tokio::test]
async fn update_requires_a_database() {
    let fake = Fake::new();
    let writer = TagWriteService {
        store: None,
        cache: &fake,
        deployments: &fake,
        budget: &fake,
        router_configured: true,
    };
    let error = writer
        .update(&request(r#"{"name":"alpha"}"#))
        .await
        .unwrap_err();
    assert_eq!(error.detail(), DATABASE_NOT_CONNECTED);
    assert!(fake.events().is_empty());
}

#[tokio::test]
async fn update_reports_a_row_that_vanished() {
    let fake = Fake::new();
    fake.with_tag(record("alpha"));
    fake.with_update_missing();
    let error = service(&fake, true)
        .update(&request(r#"{"name":"alpha"}"#))
        .await
        .unwrap_err();
    assert_eq!(error.detail(), "404: Tag alpha not found");
    let events = fake.events();
    assert_eq!(events.len(), 4);
    assert!(matches!(events.last(), Some(Event::Update(_, _))));
}

#[tokio::test]
async fn delete_invalidates_both_keys() {
    let fake = Fake::new();
    fake.with_tag(record("alpha"));
    let response = service(&fake, true).delete("alpha").await.unwrap();
    assert_eq!(response.message, "Tag alpha deleted successfully");
    assert_eq!(
        fake.events(),
        vec![
            Event::Find(String::from("alpha")),
            Event::Delete(String::from("alpha")),
            Event::Evict(vec![
                String::from("tag:alpha"),
                String::from("tag_registry"),
            ]),
        ]
    );
}

#[tokio::test]
async fn delete_missing_tag_is_a_server_error() {
    let fake = Fake::new();
    let error = service(&fake, true).delete("alpha").await.unwrap_err();
    assert_eq!(error.detail(), "404: Tag alpha not found");
    assert_eq!(fake.events(), vec![Event::Find(String::from("alpha"))]);
}

#[tokio::test]
async fn delete_requires_a_database() {
    let fake = Fake::new();
    let writer = TagWriteService {
        store: None,
        cache: &fake,
        deployments: &fake,
        budget: &fake,
        router_configured: true,
    };
    let error = writer.delete("alpha").await.unwrap_err();
    assert_eq!(error.detail(), DATABASE_NOT_CONNECTED);
    assert!(fake.events().is_empty());
}

#[tokio::test]
async fn delete_reports_a_row_that_vanished() {
    let fake = Fake::new();
    fake.with_tag(record("alpha"));
    fake.with_delete_missing();
    let error = service(&fake, true).delete("alpha").await.unwrap_err();
    assert_eq!(error.detail(), "the tag row alpha was not deleted");
    assert_eq!(
        fake.events(),
        vec![
            Event::Find(String::from("alpha")),
            Event::Delete(String::from("alpha")),
        ]
    );
}

#[tokio::test]
async fn decode_distinguishes_a_null_budget_duration_from_omission() {
    let omitted = decode_tag_request(br#"{"name":"alpha"}"#).unwrap();
    assert_eq!(omitted.budget_duration, None);
    assert!(!omitted.supplied.contains("budget_duration"));
    let explicit = decode_tag_request(br#"{"name":"alpha","budget_duration":null}"#).unwrap();
    assert_eq!(explicit.budget_duration, None);
    assert!(explicit.supplied.contains("budget_duration"));
    assert_eq!(
        explicit.supplied.into_iter().collect::<Vec<_>>(),
        [String::from("budget_duration"), String::from("name")]
    );
}

#[tokio::test]
async fn decode_keeps_amounts_and_limits_in_the_dump() {
    let decoded = request(
        r#"{"name":"alpha","max_budget":12.5,"soft_budget":0,"tpm_limit":7,"model_max_budget":{"gpt-4o":3},"model_info":{"id":"name"}}"#,
    );
    let dump = decoded.model_dump();
    assert_eq!(dump.get("max_budget"), Some(&json("12.5")));
    assert_eq!(dump.get("soft_budget"), Some(&json("0.0")));
    assert_eq!(dump.get("tpm_limit"), Some(&json("7")));
    assert_eq!(dump.get("model_max_budget"), Some(&json(r#"{"gpt-4o":3}"#)));
    assert_eq!(dump.get("model_info"), Some(&json(r#"{"id":"name"}"#)));
    assert!(!dump.contains_key("description"));
    assert!(!dump.contains_key("budget_duration"));
}

#[tokio::test]
async fn decode_rejects_a_wrong_field_type_with_its_name() {
    let error = decode_tag_request(br#"{"name":"alpha","max_budget":"many"}"#).unwrap_err();
    assert!(error.to_string().contains("max_budget"));
}

#[tokio::test]
async fn decode_requires_a_name() {
    let error = decode_tag_request(br#"{"description":"x"}"#).unwrap_err();
    assert!(error.to_string().contains("name"));
}

#[tokio::test]
async fn decode_rejects_a_body_that_is_not_an_object() {
    let error = decode_tag_request(b"[]").unwrap_err();
    assert!(error.to_string().contains("not a JSON object"));
}

#[tokio::test]
async fn decode_rejects_broken_json() {
    let error = decode_tag_request(b"{").unwrap_err();
    assert!(matches!(error, TagDecodeError::Json(_)));
}

#[tokio::test]
async fn decode_tag_delete_reads_the_name() {
    let value: JsonValue = serde_json::from_str(r#"{"name":"alpha"}"#).unwrap();
    let delete = tag_delete_from_value(&value).unwrap();
    assert_eq!(delete.name, "alpha");
    let missing: JsonValue = serde_json::from_str(r#"{"description":"x"}"#).unwrap();
    let error = tag_delete_from_value(&missing).unwrap_err();
    assert!(error.to_string().contains("name"));
}

#[tokio::test]
async fn decode_tag_info_reads_the_names() {
    let value: JsonValue = serde_json::from_str(r#"{"names":["one","two"]}"#).unwrap();
    let info = tag_info_from_value(&value).unwrap();
    assert_eq!(info.names, vec![String::from("one"), String::from("two")]);
}
