#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::{Value, json};

use super::error::ModelInfoError;
use super::pipeline::{
    Effects, Loaded, Query, Settings, by_id, list, model_access_groups, proxy_model_names,
    user_model,
};
use super::public_name::{
    deployment_matches_allowed_model_names, translate_model_name_for_response,
};

fn object(value: Value) -> JsonObject {
    serde_json::from_value(value).unwrap()
}

fn value(rows: &JsonObject) -> Value {
    serde_json::to_value(rows).unwrap()
}

fn row(name: &str, id: &str, params: Value, info: Value) -> JsonObject {
    object(json!({
        "model_name": name,
        "litellm_params": params,
        "model_info": merge_id(id, info),
    }))
}

fn merge_id(id: &str, info: Value) -> Value {
    match info {
        Value::Object(mut fields) => {
            fields.insert("id".to_owned(), Value::String(id.to_owned()));
            Value::Object(fields)
        }
        other => other,
    }
}

fn key(models: &[&str], team_models: &[&str], role: Option<UserRole>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    if !models.is_empty() {
        fields.insert(
            "models".to_owned(),
            JsonData::Array(
                models
                    .iter()
                    .map(|name| JsonData::String((*name).to_owned()))
                    .collect(),
            ),
        );
    }
    if !team_models.is_empty() {
        fields.insert(
            "team_models".to_owned(),
            JsonData::Array(
                team_models
                    .iter()
                    .map(|name| JsonData::String((*name).to_owned()))
                    .collect(),
            ),
        );
    }
    if let Some(role) = role {
        fields.insert("user_role".to_owned(), JsonData::String(role.to_string()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

#[derive(Default)]
struct FakeEffects {
    database: bool,
    annotate: bool,
    drop_unannotated: bool,
    unhealthy: BTreeSet<String>,
    callback_hidden: BTreeSet<String>,
    row_hidden: bool,
    byok_allowed: Option<BTreeSet<String>>,
    team_kept: Option<Vec<String>>,
    redact_secrets: bool,
}

fn scrub(deployment: &mut JsonObject) {
    let Some(Json::Object(params)) = deployment.get_mut("litellm_params") else {
        return;
    };
    params.shift_remove("api_key");
    params.shift_remove("client_secret");
}

#[async_trait]
impl Effects for FakeEffects {
    async fn enrich(&self, mut model: JsonObject) -> Result<JsonObject, ModelInfoError> {
        if self.redact_secrets {
            scrub(&mut model);
        }
        Ok(model)
    }

    async fn scope(
        &self,
        mut models: Vec<JsonObject>,
        _caller: &UserAPIKeyAuth,
        visible_only: bool,
    ) -> Result<Vec<JsonObject>, ModelInfoError> {
        if self.annotate {
            for model in &mut models {
                let info = match model.get_mut("model_info") {
                    Some(Json::Object(fields)) => fields,
                    _ => continue,
                };
                info.insert("direct_access".to_owned(), Json::Bool(true));
                info.insert("access_via_team_ids".to_owned(), Json::List(Vec::new()));
            }
        }
        if visible_only && self.drop_unannotated {
            models.retain(|model| {
                matches!(
                    model.get("model_info"),
                    Some(Json::Object(info)) if info.contains_key("direct_access")
                )
            });
        }
        Ok(models)
    }

    async fn without_foreign_byok(
        &self,
        models: Vec<JsonObject>,
        _caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError> {
        let Some(allowed) = &self.byok_allowed else {
            return Ok(models);
        };
        Ok(models
            .into_iter()
            .filter(|model| {
                let Some(Json::Object(info)) = model.get("model_info") else {
                    return true;
                };
                match info.get("team_id") {
                    Some(Json::Text(team)) => allowed.contains(team),
                    _ => true,
                }
            })
            .collect())
    }

    async fn filter_by_team(
        &self,
        models: Vec<JsonObject>,
        _team_id: &str,
        _caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError> {
        let Some(kept) = &self.team_kept else {
            return Ok(Vec::new());
        };
        Ok(models
            .into_iter()
            .filter(|model| match model.get("model_name") {
                Some(Json::Text(name)) => kept.contains(name),
                _ => false,
            })
            .collect())
    }

    async fn hidden_unhealthy(
        &self,
        _healthy_only: bool,
    ) -> Result<BTreeSet<String>, ModelInfoError> {
        Ok(self.unhealthy.clone())
    }

    async fn hidden_by_callbacks(
        &self,
        _caller: &UserAPIKeyAuth,
        _names: &[String],
    ) -> Result<BTreeSet<String>, ModelInfoError> {
        Ok(self.callback_hidden.clone())
    }

    async fn row_hidden_by_callbacks(
        &self,
        _caller: &UserAPIKeyAuth,
        _row: &JsonObject,
    ) -> Result<bool, ModelInfoError> {
        Ok(self.row_hidden)
    }

    async fn redact(&self, mut deployment: JsonObject) -> Result<JsonObject, ModelInfoError> {
        scrub(&mut deployment);
        Ok(deployment)
    }

    fn database_connected(&self) -> bool {
        self.database
    }
}

fn loaded() -> Loaded {
    Loaded {
        model_list: true,
        router: true,
    }
}

fn names(response: &JsonObject) -> Vec<String> {
    let data = response.get("data").unwrap();
    let Json::List(rows) = data else {
        panic!("the list branch answers a data list");
    };
    rows.iter()
        .map(|row| match row {
            Json::Object(fields) => match fields.get("model_name") {
                Some(Json::Text(name)) => name.clone(),
                _ => String::new(),
            },
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                String::new()
            }
        })
        .collect()
}

async fn listing(models: Vec<JsonObject>, caller: &UserAPIKeyAuth) -> JsonObject {
    list(
        loaded(),
        models,
        Vec::new(),
        caller,
        &Query::default(),
        Settings::default(),
        &FakeEffects::default(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn v1_info() {
    let models = vec![
        row(
            "first",
            "id-1",
            json!({"model": "openai/gpt-4o"}),
            json!({}),
        ),
        row(
            "second",
            "id-2",
            json!({"model": "openai/gpt-4o-mini"}),
            json!({}),
        ),
    ];
    let response = listing(models, &key(&[], &[], None)).await;
    assert_eq!(names(&response), vec!["first", "second"]);
    assert_eq!(response.len(), 1);
}

#[tokio::test]
async fn team_public_name() {
    let models = vec![
        row(
            "model_name_team-a_7",
            "7",
            json!({"model": "openai/gpt-4o"}),
            json!({"team_id": "team-a", "team_public_model_name": "public-model"}),
        ),
        row(
            "plain",
            "8",
            json!({"model": "openai/gpt-4o-mini"}),
            json!({}),
        ),
    ];
    let response = listing(models, &key(&[], &[], None)).await;
    assert_eq!(names(&response), vec!["public-model", "plain"]);
    let Json::List(rows) = response.get("data").unwrap() else {
        panic!("data list");
    };
    let Json::Object(first) = &rows[0] else {
        panic!("row object");
    };
    assert_eq!(
        first.get("model_name"),
        Some(&Json::Text("public-model".to_owned()))
    );
}

#[tokio::test]
async fn key_model_allowlist() {
    let models = vec![
        row("allowed", "a", json!({"model": "openai/gpt-4o"}), json!({})),
        row("other", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let caller = key(&["allowed"], &[], None);
    let response = listing(models, &caller).await;
    assert_eq!(names(&response), vec!["allowed"]);
}

#[tokio::test]
async fn wildcard_expansion() {
    let models = vec![
        row("openai/*", "w", json!({"model": "openai/*"}), json!({})),
        row(
            "openai/gpt-4o",
            "a",
            json!({"model": "openai/gpt-4o"}),
            json!({}),
        ),
    ];
    let response = listing(models, &key(&[], &[], None)).await;
    let listed = names(&response);
    assert!(listed.iter().any(|name| name == "openai/gpt-4o"));
    assert!(!listed.iter().any(|name| name == "openai/*"));
}

#[tokio::test]
async fn db_deployment() {
    let models = vec![
        row("first", "a", json!({"model": "openai/gpt-4o"}), json!({})),
        row("second", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let effects = FakeEffects {
        database: true,
        annotate: true,
        ..FakeEffects::default()
    };
    let response = list(
        loaded(),
        models,
        Vec::new(),
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &effects,
    )
    .await
    .unwrap();
    let Json::List(rows) = response.get("data").unwrap() else {
        panic!("data list");
    };
    for given in rows {
        let Json::Object(fields) = given else {
            panic!("row object");
        };
        let Some(Json::Object(info)) = fields.get("model_info") else {
            panic!("model_info object");
        };
        assert_eq!(info.get("direct_access"), Some(&Json::Bool(true)));
    }
}

#[tokio::test]
async fn secret_free_model_info() {
    let models = vec![row(
        "secretive",
        "a",
        json!({"model": "openai/gpt-4o", "api_key": "sk-secret", "api_base": "https://example.com"}),
        json!({}),
    )];
    let effects = FakeEffects {
        redact_secrets: true,
        ..FakeEffects::default()
    };
    let response = list(
        loaded(),
        models,
        Vec::new(),
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &effects,
    )
    .await
    .unwrap();
    let Json::List(rows) = response.get("data").unwrap() else {
        panic!("data list");
    };
    let Json::Object(fields) = &rows[0] else {
        panic!("row object");
    };
    let Some(Json::Object(params)) = fields.get("litellm_params") else {
        panic!("litellm_params object");
    };
    assert!(params.get("api_key").is_none());
    assert_eq!(
        params.get("api_base"),
        Some(&Json::Text("https://example.com".to_owned()))
    );
}

#[test]
fn public_name_no_mutation() {
    let original = row(
        "model_name_team-a_7",
        "7",
        json!({"model": "openai/gpt-4o"}),
        json!({"team_id": "team-a", "team_public_model_name": "public-model"}),
    );
    let before = value(&original);
    let translated = translate_model_name_for_response(&original);
    assert_eq!(value(&original), before);
    assert_eq!(
        translated.get("model_name"),
        Some(&Json::Text("public-model".to_owned()))
    );
}

#[test]
fn public_name_prefix_gate() {
    let model = row(
        "some_other_name",
        "7",
        json!({"model": "openai/gpt-4o"}),
        json!({"team_id": "team-a", "team_public_model_name": "public-model"}),
    );
    let translated = translate_model_name_for_response(&model);
    assert_eq!(
        translated.get("model_name"),
        Some(&Json::Text("some_other_name".to_owned()))
    );
}

#[test]
fn malformed_public_metadata() {
    let non_object = object(json!({"model_name": "model_name_team-a_7", "model_info": "nope"}));
    assert_eq!(
        translate_model_name_for_response(&non_object).get("model_name"),
        Some(&Json::Text("model_name_team-a_7".to_owned()))
    );
    let missing_team = row(
        "model_name_team-a_7",
        "7",
        json!({"model": "openai/gpt-4o"}),
        json!({"team_public_model_name": "public-model"}),
    );
    assert_eq!(
        translate_model_name_for_response(&missing_team).get("model_name"),
        Some(&Json::Text("model_name_team-a_7".to_owned()))
    );
    let empty_team = row(
        "model_name__7",
        "7",
        json!({"model": "openai/gpt-4o"}),
        json!({"team_id": "", "team_public_model_name": "public-model"}),
    );
    assert_eq!(
        translate_model_name_for_response(&empty_team).get("model_name"),
        Some(&Json::Text("model_name__7".to_owned()))
    );
    let public_not_text = row(
        "model_name_team-a_7",
        "7",
        json!({"model": "openai/gpt-4o"}),
        json!({"team_id": "team-a", "team_public_model_name": 7}),
    );
    assert_eq!(
        translate_model_name_for_response(&public_not_text).get("model_name"),
        Some(&Json::Text("model_name_team-a_7".to_owned()))
    );
}

#[test]
fn internal_name_first() {
    let model = row(
        "model_name_team-a_7",
        "7",
        json!({"model": "openai/gpt-4o"}),
        json!({"team_id": "team-a", "team_public_model_name": "public-model"}),
    );
    let internal_only: BTreeSet<String> = ["model_name_team-a_7".to_owned()].into_iter().collect();
    assert!(deployment_matches_allowed_model_names(
        &model,
        &internal_only
    ));
    let public_only: BTreeSet<String> = ["public-model".to_owned()].into_iter().collect();
    assert!(deployment_matches_allowed_model_names(&model, &public_only));
    let neither: BTreeSet<String> = ["something-else".to_owned()].into_iter().collect();
    assert!(!deployment_matches_allowed_model_names(&model, &neither));
}

#[tokio::test]
async fn model_list_missing() {
    let error = list(
        Loaded::default(),
        Vec::new(),
        Vec::new(),
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &FakeEffects::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    let Value::Object(detail) = serde_json::to_value(&error.detail).unwrap() else {
        panic!("detail object");
    };
    assert_eq!(
        detail.get("error"),
        Some(&Value::String(super::error::MODEL_LIST_MISSING.to_owned()))
    );
}

#[tokio::test]
async fn router_missing() {
    let error = list(
        Loaded {
            model_list: true,
            router: false,
        },
        Vec::new(),
        Vec::new(),
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &FakeEffects::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.detail,
        Json::Object(
            [(
                "error".to_owned(),
                Json::Text(super::error::ROUTER_MISSING.to_owned()),
            )]
            .into_iter()
            .collect()
        )
    );
}

#[tokio::test]
async fn database_required_for_team_options() {
    let caller = key(&[], &[], None);
    let row = row("first", "a", json!({"model": "openai/gpt-4o"}), json!({}));
    for query in [
        Query {
            include_team_models: true,
            ..Query::default()
        },
        Query {
            team_id: Some("team-a".to_owned()),
            ..Query::default()
        },
    ] {
        let error = list(
            loaded(),
            vec![row.clone()],
            Vec::new(),
            &caller,
            &query,
            Settings::default(),
            &FakeEffects::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    }
    let blank = Query {
        team_id: Some("   ".to_owned()),
        ..Query::default()
    };
    let response = list(
        loaded(),
        vec![row],
        Vec::new(),
        &caller,
        &blank,
        Settings::default(),
        &FakeEffects::default(),
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["first"]);
}

#[tokio::test]
async fn id_not_found() {
    let error = by_id(
        loaded(),
        None,
        "missing-id",
        &key(&[], &[], None),
        &Query::default(),
        &FakeEffects::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Object(
            [(
                "error".to_owned(),
                Json::Text("Model id = missing-id not found on litellm proxy".to_owned()),
            )]
            .into_iter()
            .collect()
        )
    );
}

#[tokio::test]
async fn id_hidden_by_callbacks() {
    let effects = FakeEffects {
        row_hidden: true,
        ..FakeEffects::default()
    };
    let error = by_id(
        loaded(),
        Some(row(
            "first",
            "a",
            json!({"model": "openai/gpt-4o"}),
            json!({}),
        )),
        "a",
        &key(&[], &[], None),
        &Query::default(),
        &effects,
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn id_skips_health_and_discoverability() {
    let effects = FakeEffects {
        unhealthy: ["first".to_owned()].into_iter().collect(),
        callback_hidden: ["first".to_owned()].into_iter().collect(),
        ..FakeEffects::default()
    };
    let hidden_row = row(
        "first",
        "a",
        json!({"model": "openai/gpt-4o"}),
        json!({"discoverable": false}),
    );
    let response = by_id(
        loaded(),
        Some(hidden_row),
        "a",
        &key(&[], &[], None),
        &Query {
            healthy_only: true,
            ..Query::default()
        },
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["first"]);
}

#[tokio::test]
async fn aliases_keep_order() {
    let model = row("primary", "a", json!({"model": "openai/gpt-4o"}), json!({}));
    let alias = row("alias", "a", json!({"model": "openai/gpt-4o"}), json!({}));
    let response = list(
        loaded(),
        vec![model],
        vec![alias],
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &FakeEffects::default(),
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["primary", "alias"]);
}

#[tokio::test]
async fn empty_grants_unrestricted() {
    let models = vec![
        row("first", "a", json!({"model": "openai/gpt-4o"}), json!({})),
        row("second", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let response = listing(models, &key(&[], &[], None)).await;
    assert_eq!(names(&response), vec!["first", "second"]);
}

#[tokio::test]
async fn infer_setting_restricted_grants_win() {
    let models = vec![
        row("first", "a", json!({"model": "openai/gpt-4o"}), json!({})),
        row("second", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let response = list(
        loaded(),
        models,
        Vec::new(),
        &key(&["first"], &[], None),
        &Query::default(),
        Settings {
            infer_model_from_keys: true,
        },
        &FakeEffects::default(),
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["first"]);
}

#[tokio::test]
async fn unhealthy_names_hide_rows() {
    let models = vec![
        row("first", "a", json!({"model": "openai/gpt-4o"}), json!({})),
        row("second", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let effects = FakeEffects {
        unhealthy: ["first".to_owned()].into_iter().collect(),
        ..FakeEffects::default()
    };
    let response = list(
        loaded(),
        models,
        Vec::new(),
        &key(&[], &[], None),
        &Query {
            healthy_only: true,
            ..Query::default()
        },
        Settings::default(),
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["second"]);
}

#[tokio::test]
async fn callback_hidden_names_hide_rows() {
    let models = vec![
        row("first", "a", json!({"model": "openai/gpt-4o"}), json!({})),
        row("second", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let effects = FakeEffects {
        callback_hidden: ["second".to_owned()].into_iter().collect(),
        ..FakeEffects::default()
    };
    let response = list(
        loaded(),
        models,
        Vec::new(),
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["first"]);
}

#[tokio::test]
async fn discoverable_false_hides_rows_from_callers_but_not_admins() {
    let models = vec![
        row(
            "first",
            "a",
            json!({"model": "openai/gpt-4o"}),
            json!({"discoverable": false}),
        ),
        row("second", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let response = listing(models.clone(), &key(&[], &[], None)).await;
    assert_eq!(names(&response), vec!["second"]);
    let admin = key(&[], &[], Some(UserRole::ProxyAdmin));
    let response = listing(models, &admin).await;
    assert_eq!(names(&response), vec!["first", "second"]);
}

#[tokio::test]
async fn team_filter_keeps_only_its_names() {
    let models = vec![
        row("first", "a", json!({"model": "openai/gpt-4o"}), json!({})),
        row("second", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let effects = FakeEffects {
        database: true,
        team_kept: Some(vec!["second".to_owned()]),
        ..FakeEffects::default()
    };
    let response = list(
        loaded(),
        models,
        Vec::new(),
        &key(&[], &[], None),
        &Query {
            team_id: Some(" team-a ".to_owned()),
            ..Query::default()
        },
        Settings::default(),
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["second"]);
}

#[tokio::test]
async fn team_filter_without_a_match_answers_empty() {
    let models = vec![row(
        "first",
        "a",
        json!({"model": "openai/gpt-4o"}),
        json!({}),
    )];
    let effects = FakeEffects {
        database: true,
        ..FakeEffects::default()
    };
    let response = list(
        loaded(),
        models,
        Vec::new(),
        &key(&[], &[], None),
        &Query {
            team_id: Some("team-a".to_owned()),
            ..Query::default()
        },
        Settings::default(),
        &effects,
    )
    .await
    .unwrap();
    assert!(names(&response).is_empty());
}

#[tokio::test]
async fn foreign_byok_rows_are_dropped() {
    let models = vec![
        row(
            "foreign",
            "a",
            json!({"model": "openai/gpt-4o"}),
            json!({"team_id": "team-b", "team_public_model_name": "shared"}),
        ),
        row("own", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    let effects = FakeEffects {
        byok_allowed: Some(["team-a".to_owned()].into_iter().collect()),
        ..FakeEffects::default()
    };
    let response = list(
        loaded(),
        models,
        Vec::new(),
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["own"]);
}

#[tokio::test]
async fn user_model_answers_before_router_checks() {
    let response = user_model(
        "unknown-model",
        JsonObject::new(),
        || "fixed-id".to_owned(),
        &FakeEffects::default(),
    )
    .await
    .unwrap();
    let Json::Object(fields) = response.get("data").unwrap() else {
        panic!("user model object");
    };
    assert_eq!(fields.get("model_name"), Some(&Json::Text("*".to_owned())));
    let Some(Json::Object(params)) = fields.get("litellm_params") else {
        panic!("litellm_params object");
    };
    assert_eq!(
        params.get("model"),
        Some(&Json::Text("unknown-model".to_owned()))
    );
    let Some(Json::Object(info)) = fields.get("model_info") else {
        panic!("model_info object");
    };
    assert_eq!(info.get("id"), Some(&Json::Text("fixed-id".to_owned())));
    assert_eq!(info.get("db_model"), Some(&Json::Bool(false)));
}

#[test]
fn proxy_names_skip_team_rows_and_keep_order() {
    let rows = vec![
        row("first", "a", json!({"model": "openai/gpt-4o"}), json!({})),
        row(
            "model_name_team-a_7",
            "7",
            json!({"model": "openai/gpt-4o"}),
            json!({"team_id": "team-a", "team_public_model_name": "public-model"}),
        ),
        row("first", "b", json!({"model": "openai/gpt-4o"}), json!({})),
    ];
    assert_eq!(proxy_model_names(&rows), vec!["first"]);
}

#[test]
fn access_groups_read_model_info() {
    let rows = vec![
        row(
            "first",
            "a",
            json!({"model": "openai/gpt-4o"}),
            json!({"access_groups": ["group-a", "group-b"]}),
        ),
        row(
            "second",
            "b",
            json!({"model": "openai/gpt-4o"}),
            json!({"access_groups": ["group-a"]}),
        ),
    ];
    let groups = model_access_groups(&rows);
    assert_eq!(
        groups.get("group-a"),
        Some(&vec!["first".to_owned(), "second".to_owned()])
    );
    assert_eq!(groups.get("group-b"), Some(&vec!["first".to_owned()]));
}
