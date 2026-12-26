#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::auth_model_lists::providers::ProviderModels as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_model_sets::ProviderModelSets;
use serde_json::Number;

use super::error::{MODEL_LIST_MISSING, ModelInfoError, ROUTER_MISSING};
use super::pipeline::rows::{model_access_groups, proxy_model_names};
use super::pipeline::{Effects, Loaded, Query, Request, Settings, by_id, list, user_model};
use super::providers::CatalogProviders;
use super::public_name::{matches_allowed, translate_for_response};

fn object(entries: Vec<(&str, Json)>) -> JsonObject {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn model_params(model: &str) -> Vec<(&'static str, Json)> {
    vec![("model", text(model))]
}

fn row(name: &str, id: &str, params: Vec<(&str, Json)>, info: Vec<(&str, Json)>) -> JsonObject {
    let mut model_info = object(info);
    model_info.insert("id".to_owned(), text(id));
    object(vec![
        ("model_name", text(name)),
        ("litellm_params", Json::Object(object(params))),
        ("model_info", Json::Object(model_info)),
    ])
}

fn team_row(name: &str, id: &str, team: &str, public: &str) -> JsonObject {
    row(
        name,
        id,
        model_params("openai/gpt-4o"),
        vec![
            ("team_id", text(team)),
            ("team_public_model_name", text(public)),
        ],
    )
}

fn fields_of(row: &Json) -> &JsonObject {
    match row {
        Json::Object(fields) => fields,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("row object");
        }
    }
}

fn object_field<'fields>(fields: &'fields JsonObject, field: &str) -> &'fields JsonObject {
    match fields.get(field) {
        Some(Json::Object(inner)) => inner,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            panic!("{field} object");
        }
    }
}

fn data_rows(response: &JsonObject) -> &[Json] {
    match response.get("data") {
        Some(Json::List(rows)) => rows,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            panic!("data list");
        }
    }
}

fn row_name(row: &Json) -> Option<&str> {
    match fields_of(row).get("model_name") {
        Some(Json::Text(name)) => Some(name.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn names(response: &JsonObject) -> Vec<String> {
    data_rows(response)
        .iter()
        .map(|row| row_name(row).unwrap_or("").to_owned())
        .collect()
}

fn translated_name(model: &JsonObject) -> Option<Json> {
    translate_for_response(model).get("model_name").cloned()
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
    if let Some(chosen_role) = role {
        fields.insert(
            "user_role".to_owned(),
            JsonData::String(chosen_role.to_string()),
        );
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

struct ScopeStub {
    annotate: bool,
    drop_unannotated: bool,
}

struct RedactStub {
    scrub_secrets: bool,
}

struct FakeEffects {
    scope: ScopeStub,
    redact: RedactStub,
    database: bool,
    row_hidden: bool,
    unhealthy: BTreeSet<String>,
    callback_hidden: BTreeSet<String>,
    byok_allowed: Option<BTreeSet<String>>,
    team_kept: Option<Vec<String>>,
}

impl FakeEffects {
    fn new() -> Self {
        Self {
            scope: ScopeStub {
                annotate: false,
                drop_unannotated: false,
            },
            redact: RedactStub {
                scrub_secrets: false,
            },
            database: false,
            row_hidden: false,
            unhealthy: BTreeSet::new(),
            callback_hidden: BTreeSet::new(),
            byok_allowed: None,
            team_kept: None,
        }
    }
}

fn byok_kept(mut models: Vec<JsonObject>, allowed: Option<&BTreeSet<String>>) -> Vec<JsonObject> {
    let Some(keep) = allowed else {
        return models;
    };
    models.retain(|model| !team_outside(model, keep));
    models
}

// A team-owned row the caller's scope does not name; a row without a team stays with every caller.
fn team_outside(model: &JsonObject, allowed: &BTreeSet<String>) -> bool {
    match model.get("model_info") {
        Some(Json::Object(info)) => match info.get("team_id") {
            Some(Json::Text(team)) => !allowed.contains(team),
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => false,
        },
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            false
        }
    }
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
        if self.redact.scrub_secrets {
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
        if self.scope.annotate {
            for model in &mut models {
                let Some(Json::Object(info)) = model.get_mut("model_info") else {
                    continue;
                };
                info.insert("direct_access".to_owned(), Json::Bool(true));
                info.insert("access_via_team_ids".to_owned(), Json::List(Vec::new()));
            }
        }
        if visible_only && self.scope.drop_unannotated {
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
        Ok(byok_kept(models, self.byok_allowed.as_ref()))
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
                None
                | Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
                ) => false,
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

// the provider sets a server keeps after loading the bundled cost map
fn bundled_sets() -> BTreeMap<ProviderId, Vec<String>> {
    let mut sets = ProviderModelSets::default();
    sets.add_known_models(&BundledCatalog::default().get());
    sets.by_provider_id()
}

fn request_of<'caller>(
    caller: &'caller UserAPIKeyAuth,
    query: &'caller Query,
    settings: Settings,
    provider_models: &'caller BTreeMap<ProviderId, Vec<String>>,
) -> Request<'caller> {
    Request {
        caller,
        query,
        settings,
        provider_models,
    }
}

async fn listing_with(
    models: Vec<JsonObject>,
    caller: &UserAPIKeyAuth,
    query: &Query,
    settings: Settings,
    effects: &FakeEffects,
) -> JsonObject {
    let sets = bundled_sets();
    let request = request_of(caller, query, settings, &sets);
    list(loaded(), models, Vec::new(), &request, effects)
        .await
        .unwrap()
}

async fn listing(models: Vec<JsonObject>, caller: &UserAPIKeyAuth) -> JsonObject {
    listing_with(
        models,
        caller,
        &Query::default(),
        Settings::default(),
        &FakeEffects::new(),
    )
    .await
}

#[tokio::test]
async fn v1_info() {
    let models = vec![
        row("first", "id-1", model_params("openai/gpt-4o"), Vec::new()),
        row(
            "second",
            "id-2",
            model_params("openai/gpt-4o-mini"),
            Vec::new(),
        ),
    ];
    let response = listing(models, &key(&[], &[], None)).await;
    assert_eq!(names(&response), vec!["first", "second"]);
    assert_eq!(response.len(), 1);
}

#[tokio::test]
async fn team_public_name() {
    let models = vec![
        team_row("model_name_team-a_7", "7", "team-a", "public-model"),
        row("plain", "8", model_params("openai/gpt-4o-mini"), Vec::new()),
    ];
    let response = listing(models, &key(&[], &[], None)).await;
    assert_eq!(names(&response), vec!["public-model", "plain"]);
    let first = fields_of(&data_rows(&response)[0]);
    assert_eq!(first.get("model_name"), Some(&text("public-model")));
}

#[tokio::test]
async fn key_model_allowlist() {
    let models = vec![
        row("allowed", "a", model_params("openai/gpt-4o"), Vec::new()),
        row("other", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let response = listing(models, &key(&["allowed"], &[], None)).await;
    assert_eq!(names(&response), vec!["allowed"]);
}

#[tokio::test]
async fn wildcard_expansion() {
    let models = vec![
        row("openai/*", "w", model_params("openai/*"), Vec::new()),
        row(
            "openai/gpt-4o",
            "a",
            model_params("openai/gpt-4o"),
            Vec::new(),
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
        row("first", "a", model_params("openai/gpt-4o"), Vec::new()),
        row("second", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let mut effects = FakeEffects::new();
    effects.database = true;
    effects.scope.annotate = true;
    let response = listing_with(
        models,
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &effects,
    )
    .await;
    let listed = data_rows(&response);
    assert_eq!(listed.len(), 2);
    let first = object_field(fields_of(&listed[0]), "model_info");
    assert_eq!(first.get("direct_access"), Some(&Json::Bool(true)));
    let second = object_field(fields_of(&listed[1]), "model_info");
    assert_eq!(second.get("direct_access"), Some(&Json::Bool(true)));
}

#[tokio::test]
async fn secret_free_model_info() {
    let models = vec![row(
        "secretive",
        "a",
        vec![
            ("model", text("openai/gpt-4o")),
            ("api_key", text("sk-secret")),
            ("api_base", text("https://example.com")),
        ],
        Vec::new(),
    )];
    let mut effects = FakeEffects::new();
    effects.redact.scrub_secrets = true;
    let response = listing_with(
        models,
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &effects,
    )
    .await;
    let params = object_field(fields_of(&data_rows(&response)[0]), "litellm_params");
    assert!(params.get("api_key").is_none());
    assert_eq!(params.get("api_base"), Some(&text("https://example.com")));
}

#[test]
fn public_name_no_mutation() {
    let original = team_row("model_name_team-a_7", "7", "team-a", "public-model");
    let snapshot = original.clone();
    let translated = translate_for_response(&original);
    assert_eq!(original, snapshot);
    assert_eq!(translated.get("model_name"), Some(&text("public-model")));
}

#[test]
fn public_name_prefix_gate() {
    let model = team_row("some_other_name", "7", "team-a", "public-model");
    assert_eq!(translated_name(&model), Some(text("some_other_name")));
}

#[test]
fn malformed_public_metadata() {
    let non_object = object(vec![
        ("model_name", text("model_name_team-a_7")),
        ("model_info", text("nope")),
    ]);
    assert_eq!(
        translated_name(&non_object),
        Some(text("model_name_team-a_7"))
    );
    let missing_team = row(
        "model_name_team-a_7",
        "7",
        model_params("openai/gpt-4o"),
        vec![("team_public_model_name", text("public-model"))],
    );
    assert_eq!(
        translated_name(&missing_team),
        Some(text("model_name_team-a_7"))
    );
    let empty_team = team_row("model_name__7", "7", "", "public-model");
    assert_eq!(translated_name(&empty_team), Some(text("model_name__7")));
    let public_not_text = row(
        "model_name_team-a_7",
        "7",
        model_params("openai/gpt-4o"),
        vec![
            ("team_id", text("team-a")),
            ("team_public_model_name", Json::Number(Number::from(7_u8))),
        ],
    );
    assert_eq!(
        translated_name(&public_not_text),
        Some(text("model_name_team-a_7"))
    );
}

#[test]
fn internal_name_first() {
    let model = team_row("model_name_team-a_7", "7", "team-a", "public-model");
    let internal_only: BTreeSet<String> = BTreeSet::from(["model_name_team-a_7".to_owned()]);
    assert!(matches_allowed(&model, &internal_only));
    let public_only: BTreeSet<String> = BTreeSet::from(["public-model".to_owned()]);
    assert!(matches_allowed(&model, &public_only));
    let neither: BTreeSet<String> = BTreeSet::from(["something-else".to_owned()]);
    assert!(!matches_allowed(&model, &neither));
}

#[tokio::test]
async fn model_list_missing() {
    let caller = key(&[], &[], None);
    let query = Query::default();
    let sets = bundled_sets();
    let request = request_of(&caller, &query, Settings::default(), &sets);
    let error = list(
        Loaded::default(),
        Vec::new(),
        Vec::new(),
        &request,
        &FakeEffects::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error.detail,
        Json::Object(object(vec![("error", text(MODEL_LIST_MISSING))]))
    );
}

#[tokio::test]
async fn router_missing() {
    let caller = key(&[], &[], None);
    let query = Query::default();
    let sets = bundled_sets();
    let request = request_of(&caller, &query, Settings::default(), &sets);
    let error = list(
        Loaded {
            model_list: true,
            router: false,
        },
        Vec::new(),
        Vec::new(),
        &request,
        &FakeEffects::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.detail,
        Json::Object(object(vec![("error", text(ROUTER_MISSING))]))
    );
}

async fn assert_database_required(query: Query) {
    let caller = key(&[], &[], None);
    let sets = bundled_sets();
    let request = request_of(&caller, &query, Settings::default(), &sets);
    let error = list(
        loaded(),
        vec![row("first", "a", model_params("openai/gpt-4o"), Vec::new())],
        Vec::new(),
        &request,
        &FakeEffects::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn database_required_for_team_options() {
    assert_database_required(Query {
        include_team_models: true,
        team_id: None,
        healthy_only: false,
    })
    .await;
    assert_database_required(Query {
        include_team_models: false,
        team_id: Some("team-a".to_owned()),
        healthy_only: false,
    })
    .await;
    let blank = Query {
        include_team_models: false,
        team_id: Some("   ".to_owned()),
        healthy_only: false,
    };
    let response = listing_with(
        vec![row("first", "a", model_params("openai/gpt-4o"), Vec::new())],
        &key(&[], &[], None),
        &blank,
        Settings::default(),
        &FakeEffects::new(),
    )
    .await;
    assert_eq!(names(&response), vec!["first"]);
}

#[tokio::test]
async fn id_not_found() {
    let caller = key(&[], &[], None);
    let query = Query::default();
    let sets = bundled_sets();
    let request = request_of(&caller, &query, Settings::default(), &sets);
    let error = by_id(loaded(), None, "missing-id", &request, &FakeEffects::new())
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Object(object(vec![(
            "error",
            text("Model id = missing-id not found on litellm proxy"),
        )]))
    );
}

#[tokio::test]
async fn id_hidden_by_callbacks() {
    let mut effects = FakeEffects::new();
    effects.row_hidden = true;
    let caller = key(&[], &[], None);
    let query = Query::default();
    let sets = bundled_sets();
    let request = request_of(&caller, &query, Settings::default(), &sets);
    let error = by_id(
        loaded(),
        Some(row("first", "a", model_params("openai/gpt-4o"), Vec::new())),
        "a",
        &request,
        &effects,
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn id_skips_health_and_discoverability() {
    let mut effects = FakeEffects::new();
    effects.unhealthy = BTreeSet::from(["first".to_owned()]);
    effects.callback_hidden = BTreeSet::from(["first".to_owned()]);
    let hidden_row = row(
        "first",
        "a",
        model_params("openai/gpt-4o"),
        vec![("discoverable", Json::Bool(false))],
    );
    let caller = key(&[], &[], None);
    let query = Query {
        include_team_models: false,
        team_id: None,
        healthy_only: true,
    };
    let sets = bundled_sets();
    let request = request_of(&caller, &query, Settings::default(), &sets);
    let response = by_id(loaded(), Some(hidden_row), "a", &request, &effects)
        .await
        .unwrap();
    assert_eq!(names(&response), vec!["first"]);
}

#[tokio::test]
async fn aliases_keep_order() {
    let model = row("primary", "a", model_params("openai/gpt-4o"), Vec::new());
    let alias = row("alias", "a", model_params("openai/gpt-4o"), Vec::new());
    let caller = key(&[], &[], None);
    let query = Query::default();
    let sets = bundled_sets();
    let request = request_of(&caller, &query, Settings::default(), &sets);
    let response = list(
        loaded(),
        vec![model],
        vec![alias],
        &request,
        &FakeEffects::new(),
    )
    .await
    .unwrap();
    assert_eq!(names(&response), vec!["primary", "alias"]);
}

#[tokio::test]
async fn empty_grants_unrestricted() {
    let models = vec![
        row("first", "a", model_params("openai/gpt-4o"), Vec::new()),
        row("second", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let response = listing(models, &key(&[], &[], None)).await;
    assert_eq!(names(&response), vec!["first", "second"]);
}

#[tokio::test]
async fn infer_setting_restricted_grants_win() {
    let models = vec![
        row("first", "a", model_params("openai/gpt-4o"), Vec::new()),
        row("second", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let response = listing_with(
        models,
        &key(&["first"], &[], None),
        &Query::default(),
        Settings {
            infer_model_from_keys: true,
        },
        &FakeEffects::new(),
    )
    .await;
    assert_eq!(names(&response), vec!["first"]);
}

#[tokio::test]
async fn unhealthy_names_hide_rows() {
    let models = vec![
        row("first", "a", model_params("openai/gpt-4o"), Vec::new()),
        row("second", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let mut effects = FakeEffects::new();
    effects.unhealthy = BTreeSet::from(["first".to_owned()]);
    let response = listing_with(
        models,
        &key(&[], &[], None),
        &Query {
            include_team_models: false,
            team_id: None,
            healthy_only: true,
        },
        Settings::default(),
        &effects,
    )
    .await;
    assert_eq!(names(&response), vec!["second"]);
}

#[tokio::test]
async fn callback_hidden_names_hide_rows() {
    let models = vec![
        row("first", "a", model_params("openai/gpt-4o"), Vec::new()),
        row("second", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let mut effects = FakeEffects::new();
    effects.callback_hidden = BTreeSet::from(["second".to_owned()]);
    let response = listing_with(
        models,
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &effects,
    )
    .await;
    assert_eq!(names(&response), vec!["first"]);
}

#[tokio::test]
async fn discoverable_false_hides_rows_from_callers_but_not_admins() {
    let models = vec![
        row(
            "first",
            "a",
            model_params("openai/gpt-4o"),
            vec![("discoverable", Json::Bool(false))],
        ),
        row("second", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let caller_response = listing(models.clone(), &key(&[], &[], None)).await;
    assert_eq!(names(&caller_response), vec!["second"]);
    let admin_response = listing(models, &key(&[], &[], Some(UserRole::ProxyAdmin))).await;
    assert_eq!(names(&admin_response), vec!["first", "second"]);
}

#[tokio::test]
async fn team_filter_keeps_only_its_names() {
    let models = vec![
        row("first", "a", model_params("openai/gpt-4o"), Vec::new()),
        row("second", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let mut effects = FakeEffects::new();
    effects.database = true;
    effects.team_kept = Some(vec!["second".to_owned()]);
    let response = listing_with(
        models,
        &key(&[], &[], None),
        &Query {
            include_team_models: false,
            team_id: Some(" team-a ".to_owned()),
            healthy_only: false,
        },
        Settings::default(),
        &effects,
    )
    .await;
    assert_eq!(names(&response), vec!["second"]);
}

#[tokio::test]
async fn team_filter_without_a_match_answers_empty() {
    let models = vec![row("first", "a", model_params("openai/gpt-4o"), Vec::new())];
    let mut effects = FakeEffects::new();
    effects.database = true;
    let response = listing_with(
        models,
        &key(&[], &[], None),
        &Query {
            include_team_models: false,
            team_id: Some("team-a".to_owned()),
            healthy_only: false,
        },
        Settings::default(),
        &effects,
    )
    .await;
    assert!(names(&response).is_empty());
}

#[tokio::test]
async fn foreign_byok_rows_are_dropped() {
    let models = vec![
        team_row("foreign", "a", "team-b", "shared"),
        row("own", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    let mut effects = FakeEffects::new();
    effects.byok_allowed = Some(BTreeSet::from(["team-a".to_owned()]));
    let response = listing_with(
        models,
        &key(&[], &[], None),
        &Query::default(),
        Settings::default(),
        &effects,
    )
    .await;
    assert_eq!(names(&response), vec!["own"]);
}

#[tokio::test]
async fn user_model_answers_before_router_checks() {
    let response = user_model(
        "unknown-model",
        JsonObject::new(),
        || "fixed-id".to_owned(),
        &FakeEffects::new(),
    )
    .await
    .unwrap();
    let Some(Json::Object(data)) = response.get("data") else {
        panic!("data object");
    };
    assert_eq!(data.get("model_name"), Some(&text("*")));
    let params = object_field(data, "litellm_params");
    assert_eq!(params.get("model"), Some(&text("unknown-model")));
    let info = object_field(data, "model_info");
    assert_eq!(info.get("id"), Some(&text("fixed-id")));
    assert_eq!(info.get("db_model"), Some(&Json::Bool(false)));
}

#[test]
fn proxy_names_skip_team_rows_and_keep_order() {
    let rows = vec![
        row("first", "a", model_params("openai/gpt-4o"), Vec::new()),
        team_row("model_name_team-a_7", "7", "team-a", "public-model"),
        row("first", "b", model_params("openai/gpt-4o"), Vec::new()),
    ];
    assert_eq!(proxy_model_names(&rows), vec!["first"]);
}

#[test]
fn valid_models_knows_only_bundled_providers() {
    let sets = bundled_sets();
    let providers = CatalogProviders::over(&sets);
    let openai = providers.valid_models(Some("openai"), None).unwrap();
    assert!(openai.iter().any(|model| model == "gpt-4o"));
    assert_eq!(providers.valid_models(Some("nope"), None), None);
}

fn openai_map(model: &str) -> ModelCatalog {
    let json = format!(r#"{{"{model}": {{"litellm_provider": "openai", "mode": "chat"}}}}"#);
    ModelCatalog::parse(json.as_bytes(), UnknownFields::Reject).unwrap()
}

async fn wildcard_names(provider_models: &BTreeMap<ProviderId, Vec<String>>) -> Vec<String> {
    let models = vec![row("openai/*", "w", model_params("openai/*"), Vec::new())];
    let caller = key(&[], &[], None);
    let query = Query::default();
    let request = request_of(&caller, &query, Settings::default(), provider_models);
    let response = list(loaded(), models, Vec::new(), &request, &FakeEffects::new())
        .await
        .unwrap();
    names(&response)
}

// the sets the server grows on a swap reach the listing: a model only the new map lists expands, and the old one stays
#[tokio::test]
async fn model_info_v1_follows_a_swapped_cost_map() {
    let mut sets = ProviderModelSets::default();
    sets.add_known_models(&openai_map("first-listed-model"));
    let before = wildcard_names(&sets.by_provider_id()).await;
    assert!(
        before
            .iter()
            .any(|name| name.ends_with("first-listed-model")),
        "{before:?}"
    );
    assert!(
        !before
            .iter()
            .any(|name| name.ends_with("second-listed-model")),
        "{before:?}"
    );
    sets.add_known_models(&openai_map("second-listed-model"));
    let after = wildcard_names(&sets.by_provider_id()).await;
    assert!(
        after
            .iter()
            .any(|name| name.ends_with("second-listed-model")),
        "{after:?}"
    );
    assert!(
        after
            .iter()
            .any(|name| name.ends_with("first-listed-model")),
        "{after:?}"
    );
}

#[test]
fn access_groups_read_model_info() {
    let rows = vec![
        row(
            "first",
            "a",
            model_params("openai/gpt-4o"),
            vec![(
                "access_groups",
                Json::List(vec![text("group-a"), text("group-b")]),
            )],
        ),
        row(
            "second",
            "b",
            model_params("openai/gpt-4o"),
            vec![("access_groups", Json::List(vec![text("group-a")]))],
        ),
    ];
    let groups = model_access_groups(&rows);
    assert_eq!(
        groups.get("group-a"),
        Some(&vec!["first".to_owned(), "second".to_owned()])
    );
    assert_eq!(groups.get("group-b"), Some(&vec!["first".to_owned()]));
}
