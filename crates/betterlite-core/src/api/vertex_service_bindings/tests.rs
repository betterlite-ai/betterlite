#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::local_ttl_cache::Settings;
use betterlite_context::error::ContextError;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use secrecy::ExposeSecret as _;

use super::{BatchProjection, ProjectionError, normalize_roles};
use crate::api::api_boundaries::ApiLimits;
use crate::api::file_credentials::routing::RoutingOutcome;
use crate::api::file_storage_contracts::batch::BatchBodyError;
use crate::api::managed_file_routes::target;

#[test]
fn responses_row_keeps_vertex_options_and_requires_input() {
    let cache = DualLocalCache::new(
        None,
        None,
        &Settings::default(),
        Arc::new(|| 0.0_f64),
        Diagnostics {
            redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
            emit: Arc::new(|_event| {}),
        },
    );
    let projection = BatchProjection {
        limits: ApiLimits::default(),
        cache: &cache,
    };
    let mut body: Object = serde_json::from_str(
        r#"{"model":"gemini-2.5-flash","input":"Explain","max_output_tokens":29}"#,
    )
    .unwrap();
    let mapped = projection.chat_body("vertex_ai", &body).unwrap();
    let expected: Object = serde_json::from_str(
        r#"{"model":"gemini-2.5-flash","messages":[{"role":"user","content":"Explain"}],"max_tokens":29,"custom_llm_provider":"vertex_ai"}"#,
    ).unwrap();
    assert_eq!(mapped, expected);
    body.insert("input".to_owned(), Json::Null);
    assert!(matches!(projection.chat_body("vertex_ai", &body),
        Err(ProjectionError::Batch(BatchBodyError::MissingInput { model })) if model == "gemini-2.5-flash"));
}

#[test]
fn developer_projection_preserves_other_roles_and_reports_the_bad_row() {
    let messages: Vec<Object> = serde_json::from_str(
        r#"[{"role":"developer","content":"Be brief","name":"drop"},{"role":"user","content":null,"name":"keep"}]"#,
    ).unwrap();
    let expected: Vec<Object> = serde_json::from_str(
        r#"[{"role":"system","content":"Be brief"},{"role":"user","content":null,"name":"keep"}]"#,
    )
    .unwrap();
    assert_eq!(normalize_roles(&messages).unwrap(), expected);
    let invalid: Vec<Object> =
        serde_json::from_str(r#"[{"role":"user"},{"role":"developer"}]"#).unwrap();
    assert!(matches!(
        normalize_roles(&invalid),
        Err(ProjectionError::Message(ContextError::MissingContent {
            index: 1
        }))
    ));
}

#[test]
fn model_selection_isolates_bucket_and_credentials_from_request_fields() {
    let mut data: JsonObject =
        serde_json::from_str(r#"{"gcs_bucket_name":"spoofed","vertex_credentials":"untrusted"}"#)
            .unwrap();
    let mut route = RoutingOutcome {
        use_model_routing: true,
        model: Some("first".to_owned()),
        original_file_id: Some("gs://alpha/object".to_owned()),
        credentials: Some(serde_json::from_str(
            r#"{"custom_llm_provider":"vertex_ai","gcs_bucket_name":"alpha","vertex_credentials":"first.json"}"#,
        ).unwrap()),
    };
    let first = target(&mut data, "encoded", "openai", &route).unwrap();
    assert_eq!(first.provider, "vertex_ai");
    assert_eq!(first.file_id, "gs://alpha/object");
    let trusted = first.trusted.unwrap();
    assert_eq!(trusted.values["gcs_bucket_name"].expose_secret(), "alpha");
    assert_eq!(
        trusted.values["vertex_credentials"].expose_secret(),
        "first.json"
    );
    route.model = Some("second".to_owned());
    route.original_file_id = Some("gs://beta/object".to_owned());
    route.credentials = Some(
        serde_json::from_str(r#"{"custom_llm_provider":"vertex_ai","gcs_bucket_name":"beta"}"#)
            .unwrap(),
    );
    let second = target(&mut data, "encoded", "openai", &route).unwrap();
    let isolated = second.trusted.unwrap();
    assert_eq!(isolated.values["gcs_bucket_name"].expose_secret(), "beta");
    assert!(!isolated.values.contains_key("vertex_credentials"));
}

#[test]
fn unified_id_needs_the_missing_hook_but_native_id_does_not() {
    let mut data = JsonObject::new();
    let direct = RoutingOutcome::default();
    let missing = target(&mut data, "bGl0ZWxsbV9wcm94eTpm", "vertex_ai", &direct).unwrap_err();
    assert_eq!(missing.status, 500);
    assert_eq!(missing.error_type, "internal_server_error");
    assert_eq!(missing.param, None);
    assert_eq!(missing.code, "500");
    let id = "gs://alpha/litellm-vertex-files/f";
    let native = target(&mut data, id, "vertex_ai", &direct).unwrap();
    assert_eq!(native.file_id, id);
    assert_eq!(native.provider, "vertex_ai");
    assert!(native.trusted.is_none());
}

const MODELS: &str = "
model_list:
  - model_name: north
    litellm_params:
      model: vertex_ai/gemini-2.5-flash
      api_base: https://shared.example
      vertex_credentials: north.json
      gcs_bucket_name: alpha
  - model_name: south
    litellm_params:
      model: vertex_ai/gemini-2.5-flash
      api_base: https://shared.example
      vertex_credentials: {project_id: south}
      bucket_name: beta
";

#[test]
fn same_endpoint_models_keep_accounts_and_buckets_separate() {
    use super::{SLOT, deployment_fields};
    use crate::api::model_credentials::prepare_data_with_credentials;
    use betterlite_config::loader::ConfigLoader;
    use betterlite_models::decisions::Json as Param;
    use std::collections::BTreeMap;

    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MODELS)
    .unwrap();
    let first = deployment_fields(&config, 0).unwrap();
    assert_eq!(
        first["vertex_credentials"],
        Param::Text("north.json".to_owned())
    );
    assert_eq!(first["gcs_bucket_name"], Param::Text("alpha".to_owned()));
    let mut data = JsonObject::from([(SLOT.to_owned(), Param::Text("0".to_owned()))]);
    let fields = JsonObject::from([(SLOT.to_owned(), Param::Text("1".to_owned()))]);
    let snapshot = prepare_data_with_credentials(&mut data, &fields, None, true).unwrap();
    assert_eq!(snapshot.values[SLOT].expose_secret(), "1");
    assert!(!data.contains_key(SLOT));
    let second = deployment_fields(&config, 1).unwrap();
    assert_eq!(second["bucket_name"], Param::Text("beta".to_owned()));
    assert!(!second.contains_key("gcs_bucket_name"));
    assert_eq!(
        second["vertex_credentials"],
        Param::Text(r#"{"project_id": "south"}"#.to_owned())
    );
    assert!(deployment_fields(&config, 2).is_none());
}
