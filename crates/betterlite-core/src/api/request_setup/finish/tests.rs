#![cfg(test)]

use betterlite_config::sections::request_setup::Settings as RequestSetupSettings;
use betterlite_models::decisions::Json;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::{PolicyRegistry, PolicySource};
use betterlite_policy::values::{Policy, PolicyGuardrails};
use indexmap::IndexMap;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_destination::RequestData;
use crate::api::request_guardrail_policy::GuardrailMetadata;
use crate::api::request_intake::input::IntakePrincipal;
use crate::api::request_metadata_safety::metadata::MetadataField;
use crate::api::request_model_overrides::RequestModelOverridesService;
use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::request_setup::finish::{
    GUARDRAIL_CONFIG_FIELD, GUARDRAILS_FIELD, GUARDRAILS_KEY, INCLUDE_RESPONSE_FIELD, MODEL_FIELD,
    POLICIES_FIELD, POLICIES_KEY, REQUESTER_IP_KEY, RequestSetup, guardrail_metadata, restore_tail,
    text_list, text_map, truncate_appended_guardrails,
};
use crate::api::request_setup::input::ClientAddress;

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn request_data(entries: &[(&'static str, Json)]) -> RequestData {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn build_setup<'service>(
    settings: &'service RequestSetupSettings,
    overrides: &'service RequestModelOverridesService,
    policies: &'service PolicyRegistry,
    attachments: &'service AttachmentRegistry,
) -> RequestSetup<'service> {
    RequestSetup {
        settings,
        overrides,
        policies,
        attachments,
        limits: ApiLimits::default(),
    }
}

// a loaded policy makes the registry initialized, so a policy name it does not hold reaches the exclusion list
fn initialized_registry() -> PolicyRegistry {
    let mut registry = PolicyRegistry::default();
    registry.add_policy(
        "placeholder",
        Policy {
            inherit: None,
            description: None,
            guardrails: PolicyGuardrails::default(),
            condition: None,
            pipeline: None,
        },
        PolicySource::Db,
    );
    registry
}

fn facts_naming_an_unknown_policy(policy: &str) -> PrincipalFacts {
    PrincipalFacts {
        metadata: IndexMap::from([(POLICIES_KEY.to_owned(), Json::List(vec![text(policy)]))]),
        // ast-grep-ignore: no-default-struct-update - the fixture sets only the field it reads
        ..PrincipalFacts::default()
    }
}

fn assert_requester_ip(
    configured: Option<bool>,
    forwarded_for: Option<&str>,
    client_host: Option<&str>,
    expected: &str,
) {
    let settings = RequestSetupSettings {
        use_x_forwarded_for: configured,
    };
    let overrides = RequestModelOverridesService::default();
    let policies = PolicyRegistry::default();
    let attachments = AttachmentRegistry::default();
    let request_setup = build_setup(&settings, &overrides, &policies, &attachments);
    let mut data = request_data(&[(
        MetadataField::Metadata.as_str(),
        Json::Object(IndexMap::new()),
    )]);
    let client = ClientAddress {
        forwarded_for: forwarded_for.map(str::to_owned),
        client_host: client_host.map(str::to_owned),
    };
    request_setup.apply_requester_ip(&mut data, &client, MetadataField::Metadata);
    assert_eq!(
        data.get(MetadataField::Metadata.as_str()),
        Some(&Json::Object(IndexMap::from([(
            REQUESTER_IP_KEY.to_owned(),
            text(expected),
        )])))
    );
}

#[test]
fn apply_requester_ip_reads_the_forwarded_for_header_only_when_enabled() {
    assert_requester_ip(
        Some(true),
        Some("203.0.113.7"),
        Some("10.0.0.1"),
        "203.0.113.7",
    );
    assert_requester_ip(Some(true), None, Some("10.0.0.1"), "10.0.0.1");
    assert_requester_ip(None, Some("203.0.113.7"), Some("10.0.0.1"), "10.0.0.1");
    assert_requester_ip(
        Some(false),
        Some("203.0.113.7"),
        Some("10.0.0.1"),
        "10.0.0.1",
    );
    assert_requester_ip(None, None, None, "");
}

#[test]
fn apply_guardrails_reports_a_policy_the_registry_does_not_hold() {
    let settings = RequestSetupSettings {
        use_x_forwarded_for: None,
    };
    let overrides = RequestModelOverridesService::default();
    let policies = initialized_registry();
    let attachments = AttachmentRegistry::default();
    let request_setup = build_setup(&settings, &overrides, &policies, &attachments);
    let facts = facts_naming_an_unknown_policy("unknown-policy");
    let mut data = request_data(&[(MODEL_FIELD, text("gpt-4o"))]);
    let excluded = request_setup
        .apply_guardrails(&mut data, &facts, MetadataField::Metadata)
        .expect("a policy missing from the registry is excluded, not an error");
    assert_eq!(excluded, vec!["unknown-policy".to_owned()]);
}

#[test]
fn apply_model_overrides_applies_the_key_alias() {
    let settings = RequestSetupSettings {
        use_x_forwarded_for: None,
    };
    let overrides = RequestModelOverridesService::default();
    let policies = PolicyRegistry::default();
    let attachments = AttachmentRegistry::default();
    let request_setup = build_setup(&settings, &overrides, &policies, &attachments);
    let principal = IntakePrincipal {
        aliases: Some(Json::Object(IndexMap::from([(
            "gpt-4".to_owned(),
            text("gpt-4o"),
        )]))),
        // ast-grep-ignore: no-default-struct-update - the fixture sets only the field it reads
        ..IntakePrincipal::default()
    };
    let mut data = request_data(&[(MODEL_FIELD, text("gpt-4"))]);
    request_setup
        .apply_model_overrides(&mut data, &principal)
        .expect("the alias only rewrites the model name");
    assert_eq!(data.get(MODEL_FIELD), Some(&text("gpt-4o")));
}

#[test]
fn restore_tail_restores_the_caller_fields() {
    let source = request_data(&[
        (MODEL_FIELD, text("caller-model")),
        (POLICIES_FIELD, Json::List(vec![text("caller-policy")])),
        (GUARDRAILS_FIELD, Json::List(vec![text("caller-guardrail")])),
        (GUARDRAIL_CONFIG_FIELD, Json::Object(IndexMap::new())),
        (INCLUDE_RESPONSE_FIELD, Json::Bool(true)),
    ]);
    let mut prepared = request_data(&[
        (MODEL_FIELD, text("intake-model")),
        (POLICIES_FIELD, Json::List(vec![text("intake-policy")])),
        (GUARDRAILS_FIELD, Json::List(vec![text("intake-guardrail")])),
        (GUARDRAIL_CONFIG_FIELD, Json::Null),
        (INCLUDE_RESPONSE_FIELD, Json::Bool(false)),
    ]);
    restore_tail(&mut prepared, &source, MetadataField::Metadata);
    assert_eq!(prepared, source);
}

#[test]
fn truncate_appended_guardrails_keeps_the_stored_prefix() {
    let source = request_data(&[(
        GUARDRAILS_FIELD,
        Json::List(vec![text("caller-a"), text("caller-b")]),
    )]);
    let mut prepared = request_data(&[(
        MetadataField::Metadata.as_str(),
        Json::Object(IndexMap::from([(
            GUARDRAILS_FIELD.to_owned(),
            Json::List(vec![
                text("stored-a"),
                text("stored-b"),
                text("appended-a"),
                text("appended-b"),
            ]),
        )])),
    )]);
    truncate_appended_guardrails(&mut prepared, &source, MetadataField::Metadata);
    assert_eq!(
        prepared.get(MetadataField::Metadata.as_str()),
        Some(&Json::Object(IndexMap::from([(
            GUARDRAILS_FIELD.to_owned(),
            Json::List(vec![text("stored-a"), text("stored-b")]),
        )])))
    );
}

#[test]
fn guardrail_metadata_keeps_both_lists() {
    let metadata = IndexMap::from([
        (
            GUARDRAILS_KEY.to_owned(),
            Json::List(vec![text("guard-a"), Json::Bool(true), text("guard-b")]),
        ),
        (POLICIES_KEY.to_owned(), Json::List(vec![text("policy-a")])),
    ]);
    assert_eq!(
        guardrail_metadata(Some(&metadata)),
        GuardrailMetadata {
            guardrails: vec!["guard-a".to_owned(), "guard-b".to_owned()],
            policies: vec!["policy-a".to_owned()],
        }
    );
    assert_eq!(guardrail_metadata(None), GuardrailMetadata::default());
}

#[test]
fn text_list_keeps_the_text_items() {
    let items = [text("first"), Json::Bool(true), Json::Null, text("second")];
    assert_eq!(
        text_list(&items),
        vec!["first".to_owned(), "second".to_owned()]
    );
}

#[test]
fn text_map_keeps_the_text_entries() {
    let value = Json::Object(IndexMap::from([
        ("first".to_owned(), text("one")),
        ("second".to_owned(), Json::Bool(false)),
        ("third".to_owned(), text("three")),
    ]));
    assert_eq!(
        text_map(Some(&value)),
        IndexMap::from([
            ("first".to_owned(), "one".to_owned()),
            ("third".to_owned(), "three".to_owned()),
        ])
    );
}
