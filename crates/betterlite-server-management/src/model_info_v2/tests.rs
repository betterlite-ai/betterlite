#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::error::ModelInfoV2Error;
use super::overlay::{ConfigOverlayPort, ConfigOverlayPortError};
use super::pipeline::{Effects, InfoFilters, Page, PageCall, Query, Request, SearchCall, list};

const NOT_AUTHORIZED: &str = "Not authorized to view this team's models";

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn object(entries: Vec<(&str, Json)>) -> JsonObject {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn row(name: &str, id: &str, info: Vec<(&str, Json)>) -> JsonObject {
    params_row(name, id, vec![("model", text("openai/gpt-4o"))], info)
}

fn params_row(
    name: &str,
    id: &str,
    params: Vec<(&str, Json)>,
    info: Vec<(&str, Json)>,
) -> JsonObject {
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
        vec![
            ("team_id", text(team)),
            ("team_public_model_name", text(public)),
        ],
    )
}

fn two_rows() -> Vec<JsonObject> {
    vec![
        row("first", "id-first", Vec::new()),
        row("second", "id-second", Vec::new()),
    ]
}

fn name_of_row(row: &JsonObject) -> String {
    match row.get("model_name") {
        Some(Json::Text(name)) => name.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            String::new()
        }
    }
}

fn name_of(row: &Json) -> String {
    if let Json::Object(fields) = row {
        return name_of_row(fields);
    }
    String::new()
}

fn fields_of(row: &Json) -> &JsonObject {
    let Json::Object(fields) = row else {
        panic!("row object");
    };
    fields
}

fn object_field<'fields>(fields: &'fields JsonObject, field: &str) -> &'fields JsonObject {
    match fields.get(field) {
        Some(Json::Object(inner)) => inner,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            panic!("{field} object")
        }
    }
}

fn data_rows(body: &JsonObject) -> &[Json] {
    match body.get("data") {
        Some(Json::List(rows)) => rows,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            panic!("data list")
        }
    }
}

fn names(body: &JsonObject) -> Vec<String> {
    data_rows(body).iter().map(name_of).collect()
}

fn number(body: &JsonObject, key: &str) -> i64 {
    match body.get(key) {
        Some(Json::Number(value)) => value.as_i64().unwrap_or_default(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("{key} number")
        }
    }
}

fn internal_body() -> Json {
    Json::Object(object(vec![(
        "error",
        Json::Object(object(vec![
            ("message", text("Internal server error")),
            ("type", text("internal_server_error")),
        ])),
    )]))
}

fn detail_text(message: &str) -> Json {
    Json::Object(object(vec![("detail", text(message))]))
}

fn detail_error(message: &str) -> Json {
    Json::Object(object(vec![(
        "detail",
        Json::Object(object(vec![("error", text(message))])),
    )]))
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::<String, JsonData>::new())).unwrap()
}

fn keep_names(models: Vec<JsonObject>, kept: Option<&[String]>) -> Vec<JsonObject> {
    let Some(names) = kept else {
        return models;
    };
    models
        .into_iter()
        .filter(|model| names.contains(&name_of_row(model)))
        .collect()
}

// field_reassign_with_default rejects a Default value plus field assignment, so tests start here
fn base_query() -> Query {
    Query::default()
}

fn slice(models: Vec<JsonObject>, call: &PageCall<'_>) -> Page {
    let skip = usize::try_from(call.page.saturating_sub(1).saturating_mul(call.size))
        .unwrap_or(usize::MAX);
    let take = usize::try_from(call.size).unwrap_or(0);
    let data = models.into_iter().skip(skip).take(take).collect();
    let total_pages = if call.total_count > 0 && call.size > 0 {
        call.total_count
            .saturating_sub(1)
            .checked_div(call.size)
            .unwrap_or(0)
            .saturating_add(1)
    } else {
        0
    };
    Page {
        data,
        total_count: call.total_count,
        current_page: call.page,
        total_pages,
        size: call.size,
    }
}

// clippy's max-struct-bools counts plain bools, so the fake's switches share the alias the other crates use
type FakeFlag = bool;

struct FakeEffects {
    database: FakeFlag,
    calls: Mutex<Vec<String>>,
    by_id_models: Vec<JsonObject>,
    enrich_failure: FakeFlag,
    team_forbidden: FakeFlag,
    team_kept: Option<Vec<String>>,
    users_only_kept: Option<Vec<String>>,
}

impl FakeEffects {
    fn new() -> Self {
        Self {
            database: true,
            calls: Mutex::new(Vec::new()),
            by_id_models: Vec::new(),
            enrich_failure: false,
            team_forbidden: false,
            team_kept: None,
            users_only_kept: None,
        }
    }

    fn record(&self, entry: String) {
        self.calls.lock().unwrap().push(entry);
    }

    fn record_names(
        &self,
        operation: &str,
        models: Vec<JsonObject>,
        kept: Option<&[String]>,
    ) -> Vec<JsonObject> {
        let listed = keep_names(models, kept);
        let joined = listed.iter().map(name_of_row).collect::<Vec<_>>().join(",");
        self.record(format!("{operation}|{joined}"));
        listed
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Effects for FakeEffects {
    fn database_connected(&self) -> bool {
        self.database
    }

    async fn by_id(
        &self,
        model_id: &str,
        search: Option<&str>,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        self.record(format!("by_id|{model_id}|{}", search.unwrap_or("None")));
        Ok(self.by_id_models.clone())
    }

    async fn search(
        &self,
        models: Vec<JsonObject>,
        _caller: &UserAPIKeyAuth,
        call: &SearchCall<'_>,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        self.record(format!(
            "search|{}|{}|{}|{}|{}",
            call.search,
            call.page,
            call.size,
            call.sort_by.unwrap_or("None"),
            call.model_name.unwrap_or("None")
        ));
        Ok(models)
    }

    async fn user_models_only(
        &self,
        models: Vec<JsonObject>,
        _caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        Ok(self.record_names("user_models_only", models, self.users_only_kept.as_deref()))
    }

    async fn team_and_direct(
        &self,
        models: Vec<JsonObject>,
        _caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        Ok(self.record_names("team_and_direct", models, None))
    }

    async fn enrich(
        &self,
        mut model: JsonObject,
        debug: bool,
    ) -> Result<JsonObject, ModelInfoV2Error> {
        self.record(format!("enrich|{}|{debug}", name_of_row(&model)));
        if self.enrich_failure {
            return Err(ModelInfoV2Error::Internal("enrichment failed".to_owned()));
        }
        if let Some(Json::Object(params)) = model.get_mut("litellm_params") {
            params.shift_remove("api_key");
            params.shift_remove("api_base");
        }
        Ok(model)
    }

    async fn filter_by_team(
        &self,
        models: Vec<JsonObject>,
        team_id: &str,
        _caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoV2Error> {
        self.record(format!("team|{team_id}"));
        if self.team_forbidden {
            return Err(ModelInfoV2Error::error(
                StatusCode::FORBIDDEN,
                NOT_AUTHORIZED,
            ));
        }
        Ok(keep_names(models, self.team_kept.as_deref()))
    }

    fn sort(
        &self,
        models: Vec<JsonObject>,
        sort_by: &str,
        sort_order: Option<&str>,
    ) -> Vec<JsonObject> {
        self.record(format!("sort|{sort_by}|{}", sort_order.unwrap_or("None")));
        models
    }

    async fn agent_rows(
        &self,
        models: Vec<JsonObject>,
        _caller: &UserAPIKeyAuth,
    ) -> Vec<JsonObject> {
        models
    }

    fn info_filters(&self, models: Vec<JsonObject>, filters: &InfoFilters<'_>) -> Vec<JsonObject> {
        self.record(format!(
            "filters|{}|{}|{}",
            filters.exclude_auto_routers,
            filters.access_group.unwrap_or("None"),
            filters.wildcard_only
        ));
        models
    }

    fn paginate(&self, models: Vec<JsonObject>, call: &PageCall<'_>) -> Page {
        self.record(format!(
            "paginate|{}|{}|{}|{}",
            call.page,
            call.size,
            call.total_count,
            call.search.unwrap_or("None")
        ));
        slice(models, call)
    }
}

struct FixedOverlay(Result<(), ConfigOverlayPortError>);

#[async_trait]
impl ConfigOverlayPort for FixedOverlay {
    async fn reload_config(&self) -> Result<(), ConfigOverlayPortError> {
        self.0
    }
}

async fn listing_with_overlay(
    rows: Vec<JsonObject>,
    query: Query,
    effects: &FakeEffects,
    overlay: &FixedOverlay,
) -> Result<JsonObject, ModelInfoV2Error> {
    let auth = caller();
    let request = Request {
        caller: &auth,
        query: &query,
    };
    list(rows, &request, effects, overlay).await
}

async fn listing(
    rows: Vec<JsonObject>,
    query: Query,
    effects: &FakeEffects,
) -> Result<JsonObject, ModelInfoV2Error> {
    listing_with_overlay(rows, query, effects, &FixedOverlay(Ok(()))).await
}

async fn response_parts(error: ModelInfoV2Error) -> (StatusCode, Json) {
    let response = error.into_response();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn config_failure_stops_pipeline() {
    let effects = FakeEffects::new();
    let overlay = FixedOverlay(Err(ConfigOverlayPortError::Reload));
    let error = listing_with_overlay(two_rows(), Query::default(), &effects, &overlay)
        .await
        .expect_err("a failed config reload stops the request");
    assert!(effects.calls().is_empty());
    let (status, body) = response_parts(error).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, internal_body());
}

#[rstest]
#[case::reload(ConfigOverlayPortError::Reload)]
#[case::passthrough(ConfigOverlayPortError::PassThrough)]
#[tokio::test]
async fn config_failure_answers_500(#[case] failure: ConfigOverlayPortError) {
    let effects = FakeEffects::new();
    let error = listing_with_overlay(
        two_rows(),
        Query::default(),
        &effects,
        &FixedOverlay(Err(failure)),
    )
    .await
    .expect_err("a reload failure is an unhandled exception");
    let (status, body) = response_parts(error).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, internal_body());
}

#[tokio::test]
async fn config_database_unavailable_answers_503() {
    let effects = FakeEffects::new();
    let overlay = FixedOverlay(Err(ConfigOverlayPortError::DatabaseUnavailable));
    let error = listing_with_overlay(two_rows(), Query::default(), &effects, &overlay)
        .await
        .expect_err("an unavailable config database is a 503");
    assert!(effects.calls().is_empty());
    let (status, body) = response_parts(error).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let Json::Object(fields) = &body else {
        panic!("object body");
    };
    let error_object = object_field(fields, "error");
    assert_eq!(error_object.get("type"), Some(&text("no_db_connection")));
    assert_eq!(error_object.get("code"), Some(&text("503")));
}

#[tokio::test]
async fn enrichment_failure_stops_pipeline() {
    let mut effects = FakeEffects::new();
    effects.enrich_failure = true;
    let error = listing(two_rows(), Query::default(), &effects)
        .await
        .expect_err("an enrichment failure stops the request");
    assert_eq!(
        effects.calls(),
        vec![
            "search||1|50|None|None".to_owned(),
            "enrich|first|false".to_owned(),
        ]
    );
    let (status, body) = response_parts(error).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, internal_body());
}

#[tokio::test]
async fn v2_info_page() {
    let mut query = base_query();
    query.page = 2;
    query.size = 1;
    let body = listing(two_rows(), query, &FakeEffects::new())
        .await
        .expect("listing");
    assert_eq!(names(&body), vec!["second"]);
    assert_eq!(number(&body, "total_count"), 2);
    assert_eq!(number(&body, "current_page"), 2);
    assert_eq!(number(&body, "total_pages"), 2);
    assert_eq!(number(&body, "size"), 1);
}

#[tokio::test]
async fn v2_info_model_id() {
    let mut effects = FakeEffects::new();
    effects.by_id_models = vec![row("only", "id-a", Vec::new())];
    let mut query = base_query();
    query.model_id = Some("id-a".to_owned());
    query.model = Some("other".to_owned());
    query.search = Some("term".to_owned());
    let body = listing(two_rows(), query, &effects)
        .await
        .expect("model id listing");
    assert_eq!(names(&body), vec!["only"]);
    assert_eq!(
        effects.calls(),
        vec![
            "by_id|id-a|term".to_owned(),
            "enrich|only|false".to_owned(),
            "filters|false|None|false".to_owned(),
            "paginate|1|50|1|term".to_owned(),
        ]
    );
    // an empty modelId is still a modelId, so the name filter and the search never run
    let mut empty = base_query();
    empty.model_id = Some(String::new());
    let mut empty_effects = FakeEffects::new();
    empty_effects.by_id_models = Vec::new();
    let empty_body = listing(two_rows(), empty, &empty_effects)
        .await
        .expect("empty model id listing");
    assert!(names(&empty_body).is_empty());
    let empty_calls = empty_effects.calls();
    assert_eq!(
        empty_calls,
        vec![
            "by_id||None".to_owned(),
            "filters|false|None|false".to_owned(),
            "paginate|1|50|0|None".to_owned(),
        ]
    );
    assert!(!empty_calls.iter().any(|call| call.starts_with("search|")));
}

#[tokio::test]
async fn v2_team_scope() {
    let mut effects = FakeEffects::new();
    effects.team_kept = Some(vec!["second".to_owned()]);
    let mut query = base_query();
    query.team_id = Some(" team-a ".to_owned());
    let body = listing(two_rows(), query, &effects)
        .await
        .expect("team listing");
    assert_eq!(names(&body), vec!["second"]);
    assert_eq!(number(&body, "total_count"), 1);
    assert!(effects.calls().contains(&"team|team-a".to_owned()));
    // a blank teamId is no filter at all
    let blank_effects = FakeEffects::new();
    let mut blank = base_query();
    blank.team_id = Some("   ".to_owned());
    let blank_body = listing(two_rows(), blank, &blank_effects)
        .await
        .expect("blank team listing");
    assert_eq!(names(&blank_body), vec!["first", "second"]);
    assert!(
        !blank_effects
            .calls()
            .iter()
            .any(|call| call.starts_with("team|"))
    );
}

#[tokio::test]
async fn v2_filter_sort() {
    let effects = FakeEffects::new();
    let mut query = base_query();
    query.sort_by = Some("model_name".to_owned());
    query.sort_order = "DESC".to_owned();
    query.exclude_auto_routers = true;
    query.access_group = Some("group-a".to_owned());
    query.wildcard_only = true;
    listing(two_rows(), query, &effects)
        .await
        .expect("sorted listing");
    assert!(effects.calls().contains(&"sort|model_name|DESC".to_owned()));
    assert!(
        effects
            .calls()
            .contains(&"filters|true|group-a|true".to_owned())
    );
}

#[tokio::test]
async fn v2_sort_order_validation() {
    // an invalid sortOrder is a 400 with LiteLLM's message
    let mut invalid = base_query();
    invalid.sort_by = Some("model_name".to_owned());
    invalid.sort_order = "Bogus".to_owned();
    let error = listing(two_rows(), invalid, &FakeEffects::new())
        .await
        .expect_err("an invalid sortOrder is rejected");
    let (status, body) = response_parts(error).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        detail_text("Invalid sortOrder: Bogus. Must be 'asc' or 'desc'")
    );
    // an empty sortOrder sorts ascending without validation
    let mut empty_order = base_query();
    empty_order.sort_by = Some("model_name".to_owned());
    empty_order.sort_order = String::new();
    let empty_order_effects = FakeEffects::new();
    listing(two_rows(), empty_order, &empty_order_effects)
        .await
        .expect("empty sortOrder listing");
    assert!(
        empty_order_effects
            .calls()
            .contains(&"sort|model_name|None".to_owned())
    );
    // a falsy sortBy skips both the validation and the sort
    let mut empty_sort = base_query();
    empty_sort.sort_by = Some(String::new());
    empty_sort.sort_order = "Bogus".to_owned();
    let empty_sort_effects = FakeEffects::new();
    listing(two_rows(), empty_sort, &empty_sort_effects)
        .await
        .expect("empty sortBy listing");
    assert!(
        !empty_sort_effects
            .calls()
            .iter()
            .any(|call| call.starts_with("sort|"))
    );
}

#[tokio::test]
async fn v2_unauthorized() {
    let mut effects = FakeEffects::new();
    effects.team_forbidden = true;
    let mut query = base_query();
    query.team_id = Some("team-a".to_owned());
    let error = listing(two_rows(), query, &effects)
        .await
        .expect_err("a foreign team is forbidden");
    let (status, body) = response_parts(error).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, detail_error(NOT_AUTHORIZED));
}

#[tokio::test]
async fn v2_secrets_redacted() {
    let secretive = params_row(
        "secretive",
        "id-secretive",
        vec![
            ("model", text("openai/gpt-4o")),
            ("api_key", text("sk-live")),
            ("api_base", text("https://internal.example")),
            ("litellm_credential_name", text("cred-a")),
        ],
        Vec::new(),
    );
    let other = params_row(
        "other",
        "id-other",
        vec![
            ("model", text("openai/gpt-4o-mini")),
            ("api_key", text("sk-two")),
        ],
        Vec::new(),
    );
    let body = listing(
        vec![secretive, other],
        Query::default(),
        &FakeEffects::new(),
    )
    .await
    .expect("redacted listing");
    let rows = data_rows(&body);
    assert_eq!(rows.len(), 2);
    let first_params = object_field(fields_of(&rows[0]), "litellm_params");
    assert!(first_params.get("api_key").is_none());
    assert!(first_params.get("api_base").is_none());
    let second_params = object_field(fields_of(&rows[1]), "litellm_params");
    assert!(second_params.get("api_key").is_none());
    assert!(second_params.get("api_base").is_none());
    assert_eq!(
        first_params.get("litellm_credential_name"),
        Some(&text("cred-a"))
    );
    assert_eq!(number(&body, "total_count"), 2);
}

#[tokio::test]
async fn empty_router_answers_before_checks() {
    let mut effects = FakeEffects::new();
    effects.database = false;
    let mut query = base_query();
    query.page = 3;
    query.size = 7;
    query.sort_by = Some("model_name".to_owned());
    query.sort_order = "Bogus".to_owned();
    let overlay = FixedOverlay(Err(ConfigOverlayPortError::DatabaseUnavailable));
    let body = listing_with_overlay(Vec::new(), query, &effects, &overlay)
        .await
        .expect("an empty router answers before every check");
    assert!(names(&body).is_empty());
    assert_eq!(number(&body, "total_count"), 0);
    assert_eq!(number(&body, "current_page"), 3);
    assert_eq!(number(&body, "total_pages"), 0);
    assert_eq!(number(&body, "size"), 7);
    assert!(effects.calls().is_empty());
}

#[tokio::test]
async fn database_missing_answers_db_not_connected() {
    let mut effects = FakeEffects::new();
    effects.database = false;
    let error = listing(two_rows(), Query::default(), &effects)
        .await
        .expect_err("a listing without a database is a 500");
    assert!(effects.calls().is_empty());
    let (status, body) = response_parts(error).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        detail_error(CommonProxyErrors::DbNotConnectedError.as_str())
    );
}

#[tokio::test]
async fn final_count_is_the_materialized_length() {
    let mut filtered = FakeEffects::new();
    filtered.team_kept = Some(vec!["first".to_owned()]);
    let mut team_query = base_query();
    team_query.team_id = Some("team-a".to_owned());
    team_query.size = 1;
    let body = listing(two_rows(), team_query, &filtered)
        .await
        .expect("counted listing");
    assert_eq!(number(&body, "total_count"), 1);
    assert_eq!(number(&body, "total_pages"), 1);
    assert!(filtered.calls().contains(&"paginate|1|1|1|None".to_owned()));
}

#[tokio::test]
async fn translation_follows_the_filters() {
    let models = vec![
        team_row(
            "model_name_team-a_internal",
            "id-team",
            "team-a",
            "public-model",
        ),
        row("plain", "id-plain", Vec::new()),
    ];
    let body = listing(models, Query::default(), &FakeEffects::new())
        .await
        .expect("translated listing");
    assert_eq!(names(&body), vec!["public-model", "plain"]);
}

#[tokio::test]
async fn user_models_then_team_models_order() {
    let mut effects = FakeEffects::new();
    effects.users_only_kept = Some(vec!["first".to_owned()]);
    let mut query = base_query();
    query.user_models_only = true;
    query.include_team_models = true;
    listing(two_rows(), query, &effects)
        .await
        .expect("team and direct listing");
    let calls = effects.calls();
    assert_eq!(
        calls,
        vec![
            "search||1|50|None|None".to_owned(),
            "user_models_only|first".to_owned(),
            "team_and_direct|first".to_owned(),
            "enrich|first|false".to_owned(),
            "filters|false|None|false".to_owned(),
            "paginate|1|50|1|None".to_owned(),
        ]
    );
}

#[tokio::test]
async fn debug_reaches_enrich() {
    let mut query = base_query();
    query.debug = true;
    let effects = FakeEffects::new();
    listing(two_rows(), query, &effects)
        .await
        .expect("debug listing");
    assert!(effects.calls().contains(&"enrich|first|true".to_owned()));
}

#[tokio::test]
async fn model_name_filter_keeps_internal_or_public() {
    let models = vec![
        team_row(
            "model_name_team-a_internal",
            "id-team",
            "team-a",
            "public-model",
        ),
        row("plain", "id-plain", Vec::new()),
    ];
    let mut by_public = base_query();
    by_public.model = Some("public-model".to_owned());
    let public_body = listing(models.clone(), by_public, &FakeEffects::new())
        .await
        .expect("public name filter");
    assert_eq!(names(&public_body), vec!["public-model"]);
    let mut by_readable = base_query();
    by_readable.model = Some("plain".to_owned());
    let readable_body = listing(models.clone(), by_readable, &FakeEffects::new())
        .await
        .expect("name filter");
    assert_eq!(names(&readable_body), vec!["plain"]);
    let mut by_other = base_query();
    by_other.model = Some("absent".to_owned());
    let other_body = listing(models, by_other, &FakeEffects::new())
        .await
        .expect("absent name filter");
    assert!(names(&other_body).is_empty());
    assert_eq!(number(&other_body, "total_count"), 0);
}

#[tokio::test]
async fn search_reads_the_query_arguments() {
    let effects = FakeEffects::new();
    let mut query = base_query();
    query.search = Some("alpha".to_owned());
    query.page = 4;
    query.size = 9;
    query.sort_by = Some("costs".to_owned());
    query.model = Some("alpha".to_owned());
    listing(two_rows(), query, &effects)
        .await
        .expect("searched listing");
    assert!(
        effects
            .calls()
            .contains(&"search|alpha|4|9|costs|alpha".to_owned())
    );
}

#[tokio::test]
async fn page_without_rows_keeps_the_zero_counts() {
    let mut effects = FakeEffects::new();
    effects.team_kept = Some(Vec::new());
    let mut query = base_query();
    query.team_id = Some("team-a".to_owned());
    let body = listing(two_rows(), query, &effects)
        .await
        .expect("empty page");
    assert!(names(&body).is_empty());
    assert_eq!(number(&body, "total_count"), 0);
    assert_eq!(number(&body, "total_pages"), 0);
    assert_eq!(number(&body, "size"), 50);
}
