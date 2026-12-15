use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_params::Settings;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_registry::classes::{ClassBuildError, SemanticIndexError};
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;

use betterlite_router::semantic_router::index::ROUTE_INDEX_MAX_BYTES;
use tempfile::tempdir;
use tokio::fs;

use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::{
    Embeddings, PERMISSION, POLICY, SEMANTIC, TestSecrets, install, install_named, ports, row,
    row_named, runtime,
};
use crate::guardrails::callback_caps::traits::GuardrailEvent;
use crate::guardrails::pipeline_executor::hooks::PipelineGuardrailLookup as _;

const INVALID_PERMISSION: &str = r#"{"guardrail":"tool_permission","mode":"pre_call","default_on":true,"rules":[{"id":"bad","tool_name":"[","decision":"allow"}]}"#;

const TYPESAFE_COMPACT: &str = r#"{"guardrail":"typesafe","mode":"pre_call"}"#;

const TYPESAFE_INITIAL: &str = concat!(
    r#"{"guardrail":"typesafe","mode":"pre_call","api_key":"explicit-key","api_base":"http://127.0.0.1:1","#,
    r#""optional_params":{"min_chars_to_evaluate":0}}"#
);

const TYPESAFE_CLOSED: &str = concat!(
    r#"{"guardrail":"typesafe","mode":"pre_call","api_key":"explicit-key","api_base":"http://127.0.0.1:1","#,
    r#""optional_params":{"min_chars_to_evaluate":0},"unreachable_fallback":"fail_closed"}"#
);

#[tokio::test]
async fn classes_refresh() {
    let settings = ports();
    let (held, store) = runtime(settings);
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let source = classes.callbacks();
    assert!(source.callbacks().await.is_empty());
    install(&held, "one", PERMISSION).await;
    let first = classes.live("one").await.unwrap();
    let again = classes.by_name("guard-one").await.unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(
        source.callbacks().await[0].class_name(),
        "ToolPermissionGuardrail"
    );
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("one", POLICY), GuardrailDefinitionLocation::Db)
        .unwrap();
    let second = classes.live("one").await.unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(
        source.callbacks().await[0].class_name(),
        "ToolPolicyGuardrail"
    );
    held.handler()
        .write()
        .await
        .delete_in_memory_guardrail("one");
    assert!(source.callbacks().await.is_empty());
    assert!(classes.live("one").await.is_none());
    install(&held, "one", POLICY).await;
    assert!(!Arc::ptr_eq(&second, &classes.live("one").await.unwrap()));
}

#[tokio::test]
async fn classes_presidio_siblings() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","output_parse_pii":true}"#,
    )
    .await;
    install(&held, "other", POLICY).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let source = classes.callbacks();
    let listed = source.callbacks().await;
    assert_eq!(
        listed
            .iter()
            .map(|item| item.guardrail().unwrap().guardrail_name().unwrap())
            .collect::<Vec<_>>(),
        ["guard-pii", "guard-other", "guard-pii", "guard-pii"]
    );
    assert!(!Arc::ptr_eq(&listed[2], &listed[3]));
    assert!(Arc::ptr_eq(&listed[2], &source.callbacks().await[2]));
    assert!(
        listed[0]
            .guardrail()
            .unwrap()
            .should_run_guardrail(
                &serde_json::from_str(r#"{"guardrails":["guard-pii"]}"#).unwrap(),
                GuardrailEvent::PreCall
            )
            .unwrap()
    );
}

#[tokio::test]
async fn classes_pipeline_forwards_the_callback_skip_flags() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(
        &held,
        "scoped",
        r#"{"guardrail":"tool_permission","mode":"pre_call","skip_system_message_in_guardrail":true,"skip_tool_message_in_guardrail":false,"scan_only_tool_results":false}"#,
    )
    .await;
    let classes = GuardrailClasses::new(held, store);
    let registered = classes.pipeline().await;
    let callback = registered.find("guard-scoped").unwrap();
    assert_eq!(
        callback.skip_flags(),
        GuardrailSkipFlags {
            skip_system_message: Some(true),
            skip_tool_message: Some(false),
            scan_only_tool_results: Some(false),
        }
    );
}

#[tokio::test]
async fn live_hide_secrets_error() {
    let (held, _store) = runtime(ports());
    let error = held
        .handler()
        .write()
        .await
        .initialize_guardrail(
            row("hide", r#"{"guardrail":"hide-secrets","mode":"pre_call"}"#),
            GuardrailDefinitionLocation::Config,
        )
        .unwrap_err();
    assert!(matches!(error, RegistryError::Enterprise(_)));
    assert_eq!(held.handler().read().await.all_callbacks().count(), 0);
}

async fn classes_startup_failure(provider: &str, text: &str) {
    let settings = ports();
    let (held, store) = runtime(settings);
    let params =
        format!(r#"{{"guardrail":"{provider}","mode":"pre_call","credentials":"private-value"}}"#);
    let config = Settings {
        guardrails: vec![row("broken", &params)],
        rejected: Vec::new(),
    };
    let failure = start_from_config(&held, &config).await.unwrap_err();
    assert!(
        GuardrailClasses::new(held, store)
            .live("broken")
            .await
            .is_none()
    );
    let message = failure.to_string();
    assert!(message.contains("guard-broken"));
    assert!(message.contains(text));
    assert!(!message.contains("private-value"));
}

#[tokio::test]
async fn classes_startup_conduct() {
    classes_startup_failure("conduct", "conduct-litellm-guard>=0.2.5").await;
}

#[tokio::test]
async fn classes_startup_pillar() {
    classes_startup_failure("pillar", "pillar has no runtime").await;
}

#[tokio::test]
async fn classes_not_built_model_armor() {
    classes_startup_failure("model_armor", "model_armor has no runtime").await;
}

#[tokio::test]
async fn classes_not_built_bedrock() {
    classes_startup_failure("bedrock", "bedrock has no runtime").await;
}

#[tokio::test]
async fn classes_retry_semantic() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "routing", SEMANTIC).await;
    install(&held, "tools", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let source = classes.callbacks();
    let initial = source.callbacks().await;
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].class_name(), "ToolPermissionGuardrail");
    let embedder = Arc::new(Embeddings::default());
    classes
        .embedder()
        .set(Arc::<Embeddings>::clone(&embedder))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    let (left, right) = tokio::join!(classes.live("routing"), classes.by_name("guard-routing"));
    assert!(Arc::ptr_eq(&left.unwrap(), &right.unwrap()));
    let updated = source.callbacks().await;
    assert_eq!(updated.len(), 2);
    assert!(Arc::ptr_eq(&initial[0], &updated[1]));
    assert_eq!(updated[0].class_name(), "SemanticGuardrail");
    assert_eq!(
        *embedder.batches.lock().unwrap(),
        [vec!["test"], vec!["example"]]
    );
}

#[tokio::test]
async fn classes_typesafe_marker() {
    let mut settings = ports();
    settings.secrets = Arc::new(TestSecrets {
        presidio: false,
        vendor: true,
    });
    let (held, store) = runtime(settings);
    install(&held, "compact", TYPESAFE_COMPACT).await;
    assert!(
        held.handler()
            .read()
            .await
            .all_callbacks()
            .next()
            .unwrap()
            .is_compression()
    );
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let guard = classes.by_name("guard-compact").await.unwrap();
    assert!(matches!(guard.as_ref(), LiveGuardrail::Typesafe(_)));
    assert!(guard.overrides().apply_guardrail && !guard.overrides().request.pre_call);
    assert_eq!(
        classes.callbacks().callbacks().await[0].class_name(),
        "TypeSafeGuardrail"
    );
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"texts":["reply"]}"#).unwrap();
    let result = guard
        .apply_guardrail(
            inputs.clone(),
            &mut BTreeMap::new(),
            GuardrailInputType::Response,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result, inputs);
}

#[tokio::test]
async fn classes_skip_missing_key() {
    let settings = ports();
    let (held, store) = runtime(settings);
    let config = Settings {
        guardrails: vec![row("missing", TYPESAFE_COMPACT)],
        rejected: Vec::new(),
    };
    assert!(start_from_config(&held, &config).await.unwrap().is_empty());
    install(
        &held,
        "configured",
        r#"{"guardrail":"typesafe","mode":"pre_call","api_key":"explicit-key"}"#,
    )
    .await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let listed = classes.callbacks().callbacks().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].guardrail().unwrap().guardrail_name(),
        Some("guard-configured")
    );
    assert!(classes.live("missing").await.is_none());
}

#[tokio::test]
async fn classes_changed_info() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "tools", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let source = classes.callbacks();
    let first = source.callbacks().await;
    assert!(!first[0].is_base_logger());
    assert!(!first[0].enforces_request_content());
    assert!(!first[0].use_native_lifecycle_hooks());
    let mut updated = row("tools", PERMISSION);
    updated.guardrail_info = Some(serde_json::from_str(r#"{"description":"changed"}"#).unwrap());
    held.handler()
        .write()
        .await
        .update_in_memory_guardrail("tools", updated, GuardrailDefinitionLocation::Db)
        .unwrap();
    let second = source.callbacks().await;
    assert!(Arc::ptr_eq(&first[0], &second[0]));
    assert!(Arc::ptr_eq(&second[0], &source.callbacks().await[0]));
}

#[tokio::test]
async fn classes_invalid_reinit_restores_previous() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "tools", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let first = classes.live("tools").await.unwrap();
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(
            &row("tools", INVALID_PERMISSION),
            GuardrailDefinitionLocation::Db,
        )
        .unwrap_err();
    let restored = classes.live("tools").await.unwrap();
    assert!(!Arc::ptr_eq(&first, &restored));
    let mut data =
        serde_json::from_str(r#"{"tools":[{"type":"function","function":{"name":"denied"}}]}"#)
            .unwrap();
    let refused = restored
        .pre_call(&mut data, "acompletion")
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("tools", POLICY), GuardrailDefinitionLocation::Db)
        .unwrap();
    let changed = classes.live("tools").await.unwrap();
    assert!(!Arc::ptr_eq(&first, &changed));
}

#[tokio::test]
async fn classes_failed_rename_restores_the_original_name() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "tools", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let original = classes.live("tools").await.unwrap();
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(
            &row_named("tools", "renamed", INVALID_PERMISSION),
            GuardrailDefinitionLocation::Db,
        )
        .unwrap_err();
    let restored = classes.live("tools").await.unwrap();
    assert!(!Arc::ptr_eq(&original, &restored));
    assert!(Arc::ptr_eq(
        &restored,
        &classes.by_name("guard-tools").await.unwrap()
    ));
    assert!(classes.by_name("renamed").await.is_none());
    let listed = classes.callbacks().callbacks().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].guardrail().unwrap().guardrail_name(),
        Some("guard-tools")
    );
}

#[tokio::test]
async fn classes_invalid_initial_skips() {
    let settings = ports();
    let (held, store) = runtime(settings);
    let config = Settings {
        guardrails: vec![row("tools", INVALID_PERMISSION)],
        rejected: Vec::new(),
    };
    assert!(start_from_config(&held, &config).await.unwrap().is_empty());
    install(&held, "policy", POLICY).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    assert!(classes.live("tools").await.is_none());
    let _policy = classes.live("policy").await.unwrap();
    let listed = classes.callbacks().callbacks().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].guardrail().unwrap().guardrail_name(),
        Some("guard-policy")
    );
}

fn typesafe_inputs() -> GuardrailApiInputs {
    serde_json::from_str(concat!(
        r#"{"model":"gpt-4o","structured_messages":["#,
        r#"{"role":"user","content":"look this up"},"#,
        r#"{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},"#,
        r#"{"role":"tool","tool_call_id":"call_1","content":"the tool result"},"#,
        r#"{"role":"user","content":"now use what you found"},"#,
        r#"{"role":"assistant","content":"done"}]}"#
    ))
    .unwrap()
}

#[tokio::test]
async fn classes_typesafe_unreachable_fallback_reinit() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "compact", TYPESAFE_INITIAL).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let first = classes.live("compact").await.unwrap();
    let inputs = typesafe_inputs();
    let mut before = BTreeMap::new();
    let open = first
        .apply_guardrail(
            inputs.clone(),
            &mut before,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(open, inputs);
    let logged = serde_json::to_value(before).unwrap();
    let record = &logged["metadata"]["standard_logging_guardrail_information"][0];
    assert_eq!(record["guardrail_status"], "guardrail_failed_to_respond");
    let closed = row("compact", TYPESAFE_CLOSED);
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&closed, GuardrailDefinitionLocation::Db)
        .unwrap();
    let second = classes.live("compact").await.unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    let mut after = BTreeMap::new();
    let refused = second
        .apply_guardrail(inputs, &mut after, GuardrailInputType::Request, None)
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        GuardrailFailure::HttpObject { status: 502, .. }
    ));
}

#[tokio::test]
async fn classes_by_name_only_builds_until_the_first_match() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "routing", SEMANTIC).await;
    install(&held, "tools", PERMISSION).await;
    install_named(&held, "duplicate", "guard-tools", SEMANTIC).await;
    let classes = GuardrailClasses::new(held, store);
    let tool = classes.live("tools").await.unwrap();
    let embedder = Arc::new(Embeddings::default());
    classes
        .embedder()
        .set(Arc::<Embeddings>::clone(&embedder))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    assert!(classes.by_name("missing").await.is_none());
    let found = classes.by_name("guard-tools").await.unwrap();
    assert!(Arc::ptr_eq(&tool, &found));
    assert!(embedder.batches.lock().unwrap().is_empty());
    assert!(classes.by_name("guard-routing").await.is_some());
    assert_eq!(embedder.batches.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn classes_semantic_invalid_routes_fail_registration() {
    let (held, store) = runtime(ports());
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let params = r#"{"guardrail":"semantic_guard","mode":"pre_call","custom_routes":[]}"#;
    let error = held
        .handler()
        .write()
        .await
        .initialize_guardrail(row("empty", params), GuardrailDefinitionLocation::Config)
        .unwrap_err();
    assert!(matches!(error, RegistryError::Class(_)));
    assert!(error.to_string().contains("no routes configured"));
    assert!(classes.live("empty").await.is_none());
    let invalid = r#"{"guardrail":"semantic_guard","mode":"pre_call","route_templates":["unknown-template"]}"#;
    let failure = held
        .handler()
        .write()
        .await
        .initialize_guardrail(row("bad", invalid), GuardrailDefinitionLocation::Config)
        .unwrap_err();
    assert!(matches!(failure, RegistryError::Class(_)));
    assert!(held.handler().read().await.guardrail_ids().next().is_none());
}

#[tokio::test]
async fn classes_semantic_routes_are_loaded_before_embedding() {
    let (held, store) = runtime(ports());
    let directory = tempdir().unwrap();
    let path = directory.path().join("routes.yaml");
    fs::write(&path, "route_name: alerts\nutterances: [example]")
        .await
        .unwrap();
    let file = serde_json::to_string(&path).unwrap();
    let params = format!(
        r#"{{"guardrail":"semantic_guard","mode":"pre_call","embedding_model":"guard-model","custom_routes_file":{file}}}"#
    );
    install(&held, "routing", &params).await;
    fs::remove_file(path).await.unwrap();
    let classes = GuardrailClasses::new(held, store);
    let embedder = Arc::new(Embeddings::default());
    classes
        .embedder()
        .set(Arc::<Embeddings>::clone(&embedder))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    assert!(classes.live("routing").await.is_some());
    assert_eq!(
        *embedder.batches.lock().unwrap(),
        [vec!["test"], vec!["example"]]
    );
}

#[tokio::test]
async fn classes_semantic_oversized_index_fails_registration() {
    let (held, _store) = runtime(ports());
    let params = SEMANTIC.replace("example", &"x".repeat(ROUTE_INDEX_MAX_BYTES));
    let failure = held
        .handler()
        .write()
        .await
        .initialize_guardrail(row("large", &params), GuardrailDefinitionLocation::Config)
        .unwrap_err();
    assert_eq!(failure.to_string(), "invalid semantic route index");
    let RegistryError::Class(cause) = failure else {
        panic!("expected a class construction error");
    };
    assert!(matches!(
        *cause,
        ClassBuildError::InvalidIndex(SemanticIndexError::TooLarge {
            limit: ROUTE_INDEX_MAX_BYTES
        })
    ));
    assert!(
        held.handler()
            .read()
            .await
            .get_guardrail_by_id("large")
            .is_none()
    );
}
