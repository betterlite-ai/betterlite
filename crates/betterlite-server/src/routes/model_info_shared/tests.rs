#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_server_management::model_info_v1::error::ModelInfoError;
use betterlite_server_management::model_info_v2::error::ModelInfoV2Error;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use super::{SpecOfRowError, build_router, lay_over, prepare_management, spec_of_row};
use crate::routes::tests::empty_config;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;

#[test]
fn the_spec_carries_only_the_top_level_extras() {
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text("id-first".to_owned()));
    info.insert("nullable".to_owned(), Json::Null);
    let mut row = JsonObject::new();
    row.insert("model_name".to_owned(), Json::Text("first".to_owned()));
    row.insert("litellm_params".to_owned(), Json::Object(JsonObject::new()));
    row.insert("model_info".to_owned(), Json::Object(info));
    row.insert("openai_client".to_owned(), Json::Text("None".to_owned()));
    let spec = spec_of_row(&row).expect("spec");
    assert_eq!(spec.model_name.as_str(), "first");
    assert_eq!(
        spec.extra.get("openai_client"),
        Some(&Json::Text("None".to_owned()))
    );
    assert!(spec.extra.get("model_name").is_none());
    assert!(spec.extra.get("litellm_params").is_none());
    assert!(spec.extra.get("model_info").is_none());
    // DeploymentSpec::new drops nulls, and the listing keeps an enriched model_info's null keys
    assert!(matches!(spec.model_info.get("nullable"), Some(Json::Null)));
}

#[test]
fn a_spec_error_carries_the_status_and_message_each_route_answers() {
    let message = "litellm_params is not an object".to_owned();
    let v1 = ModelInfoError::from(SpecOfRowError(message.clone()));
    assert_eq!(v1.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v1.detail, Json::Text(message.clone()));
    let v2 = ModelInfoV2Error::from(SpecOfRowError(message.clone()));
    match v2 {
        ModelInfoV2Error::Detail { status, detail } => {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(detail, Json::Text(message));
        }
        ModelInfoV2Error::DatabaseUnavailable | ModelInfoV2Error::Internal(_) => {
            panic!("a spec error answers the detail envelope")
        }
    }
}

#[test]
fn managed_entries_get_an_id_and_lose_their_api_key() {
    let config = empty_config();
    let mut params = JsonObject::new();
    params.insert("api_key".to_owned(), Json::Text("sk-secret".to_owned()));
    let mut entries = vec![ModelEntry {
        model_name: "chat".to_owned(),
        litellm_params: params,
        model_info: JsonObject::new(),
        extra: JsonObject::new(),
    }];
    prepare_management(&config, &mut entries);
    assert!(entries[0].model_info.contains_key("id"));
    assert!(!entries[0].litellm_params.contains_key("api_key"));
}

const RESERVED_ROWS: &str = "
model_list:
  - model_name: complete
    litellm_params: {model: openai/gpt-4o}
    model_info:
      id: complete-id
      ptu_count: 2
      cost_per_ptu_per_hour: 3
      ptu_effective_from: '2026-01-01T00:00:00Z'
      team_id: os.environ/TEAM
  - model_name: unpaired
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: unpaired-id, ptu_count: 2, team_id: team-a}
  - model_name: undeclared
    litellm_params: {model: openai/gpt-4o-mini}
    model_info:
      ptu_count: 2
      cost_per_ptu_per_hour: 3
      ptu_effective_from: '2026-01-01T00:00:00Z'
      team_id: team-a
";

type Prepare = fn(&Config, &mut [ModelEntry]);

#[rstest]
#[case::management_attributed(prepare_management as Prepare, "true", &["complete"][..], true)]
#[case::management_unattributed(
    prepare_management as Prepare,
    "false",
    &["complete", "unpaired", "undeclared"][..],
    false
)]
#[case::model_info_attributed(lay_over as Prepare, "true", &["complete"][..], true)]
#[case::model_info_unattributed(
    lay_over as Prepare,
    "false",
    &["complete", "unpaired", "undeclared"][..],
    false
)]
fn route_routers_register_only_complete_attributed_reservations(
    #[case] prepare: Prepare,
    #[case] flag: &str,
    #[case] registered: &[&str],
    #[case] zeroed: bool,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("TEAM".to_owned(), "team-a".to_owned())]),
    }
    .load(RESERVED_ROWS)
    .expect("the reserved rows load");
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let environment = BTreeMap::from([(
        "LITELLM_ENABLE_PTU_COST_ATTRIBUTION".to_owned(),
        flag.to_owned(),
    )]);
    let shared = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    let router = build_router(&config, prepare, &shared).expect("the route router builds");
    let snapshot = router.catalog_snapshot();
    let names: Vec<&str> = snapshot
        .models
        .iter()
        .map(|deployment| deployment.model_name.as_str())
        .collect();
    assert_eq!(names, registered);
    assert_eq!(
        snapshot.models[0]
            .litellm_params
            .contains_key("input_cost_per_token"),
        zeroed
    );
    assert_eq!(
        snapshot.models[0].model_info.get("team_id"),
        Some(&Json::Text("team-a".to_owned()))
    );
}
