#![cfg(test)]

mod postgres;
mod support;

use std::collections::BTreeMap;

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::resource_repository::config::{ConfigError, decode_config_json};
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::model_block::reload::WriteReload;
use crate::model_capability_slot::SlotGrant;
use crate::model_team_assignment::types::{
    PatchSources, StoredDeployment, TeamAssignment, UpdateDeployment,
};
use crate::model_write_fields::access::ModelWriteAccess;
use crate::model_write_fields::member::MemberRouterWrite;
use crate::team_models::store::TeamModelStore;
use rstest::rstest;
use uuid::Uuid;

use super::error::{
    BLOCKED_ADMIN_ONLY, CONFIG_MODEL, DB_NOT_CONNECTED, HttpDetail, HttpFailure, PatchFailure,
    STORAGE_DISABLED,
};
use super::ports::{MemberMarker, StoredGeneralSettings};
use super::request::decode;
use super::response::{UpdatedRow, failure};
use super::service::{Dependencies, patch_stored_model};
use super::store::StoredRow;
use support::{
    CredentialRefusal, FakeAudit, FakeCache, FakePatchStore, FakePolicy, FakeReload, FakeRename,
    FakeTeamRows, FakeTeamStore, Flag, NoLive, NoLoadedCatalog, StoreFailure, TestRouter, access,
    cipher, object, plain_user, proxy_admin, row_of, sealed, text,
};

struct Harness {
    store: FakePatchStore,
    policy: FakePolicy,
    rename: FakeRename,
    audit: FakeAudit,
    team_rows: FakeTeamRows,
    team_store: FakeTeamStore,
    cache: FakeCache,
    team_access: TeamAccess,
    caller: TeamCaller,
    config_model_ids: Vec<String>,
    store_model_in_db: bool,
    settings: Option<StoredGeneralSettings>,
}

impl Harness {
    fn new(store: FakePatchStore) -> Self {
        Self {
            store,
            policy: FakePolicy::default(),
            rename: FakeRename::default(),
            audit: FakeAudit::default(),
            team_rows: FakeTeamRows::with_team("team-2"),
            team_store: FakeTeamStore,
            cache: FakeCache,
            team_access: access(),
            caller: proxy_admin(),
            config_model_ids: Vec::new(),
            store_model_in_db: true,
            settings: None,
        }
    }

    fn with_row() -> Self {
        Self::new(FakePatchStore::with_row(stored_row(r#"{"id":"m-1"}"#)))
    }

    fn with_team_row() -> Self {
        Self::new(FakePatchStore::with_row(stored_row(
            r#"{"id":"m-1","team_id":"team-2"}"#,
        )))
    }

    async fn patch<H>(
        &self,
        body: &str,
        reload: &mut dyn WriteReload,
        router: Option<&H>,
    ) -> Result<StoredRow, PatchFailure>
    where
        H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment>,
        H::Grant: SlotGrant,
    {
        let request = decode(body.as_bytes()).expect("the request decodes");
        let write_access = ModelWriteAccess {
            teams: &self.team_rows,
            team_access: &self.team_access,
        };
        let store: &dyn TeamModelStore = &self.team_store;
        let teams = TeamAssignment {
            store: Some(store),
            deployments: None,
            access: Some(&self.team_access),
            cache: &self.cache,
            caller: &self.caller,
        };
        let attribution = Flag { enabled: false };
        let codec = cipher();
        let sources = PatchSources {
            cipher: &codec,
            live: &NoLive,
            loaded: &NoLoadedCatalog,
            attribution: &attribution,
        };
        let dependencies = Dependencies {
            store: &self.store,
            store_model_in_db: self.store_model_in_db,
            general_settings: self.settings.as_ref(),
            config_model_ids: &self.config_model_ids,
            teams,
            model_write: &write_access,
            sources,
            policy: &self.policy,
            member_router: router,
            rename: &self.rename,
            audit: &self.audit,
            catalog: None,
            environment: None,
            now: now(),
        };
        patch_stored_model("m-1", &request, &self.caller, &dependencies, reload).await
    }
}

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-12-10T01:02:03.456Z")
        .expect("the clock parses")
        .with_timezone(&chrono::Utc)
}

const MODEL_PARAMS: &str = r#"{"model":"openai/gpt-4o"}"#;

fn stored_row(model_info: &str) -> StoredRow {
    row_of(
        "m-1",
        "alias",
        object(MODEL_PARAMS),
        object(model_info),
        false,
    )
}

fn secret_row() -> StoredRow {
    let mut params = object(MODEL_PARAMS);
    params.insert(
        "litellm_credential_name".to_owned(),
        text(&sealed("shared-openai")),
    );
    row_of("m-1", "alias", params, object(r#"{"id":"m-1"}"#), false)
}

fn proxy_error(failure: &PatchFailure) -> &ProxyException {
    match failure {
        PatchFailure::Proxy(exception) => exception,
        PatchFailure::Http(http) => panic!("a ProxyException, not {http:?}"),
    }
}

fn http_failure(failure: &PatchFailure) -> &HttpFailure {
    match failure {
        PatchFailure::Http(http) => http,
        PatchFailure::Proxy(exception) => panic!("an HTTPException, not {exception:?}"),
    }
}

// Every patch envelope is an object: the row body and both detail shapes.
async fn object_body(response: Response) -> JsonObject {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let body: Json = serde_json::from_slice(&bytes).expect("the body is JSON");
    let Json::Object(fields) = body else {
        panic!("the body is an object");
    };
    fields
}

async fn rejected(
    world: &Harness,
    patch: &str,
    member_router: Option<&TestRouter>,
) -> PatchFailure {
    let mut reload = FakeReload::failing();
    world
        .patch(patch, &mut reload, member_router)
        .await
        .expect_err("the patch is refused")
}

// A stored general_settings row as the DB reader returns it; the config flag stays off so only the row decides.
fn stored_settings(world: Harness, row: &str) -> Harness {
    Harness {
        store_model_in_db: false,
        settings: Some(Ok(
            serde_json::from_str(row).expect("the settings row is JSON")
        )),
        ..world
    }
}

async fn rejected_storage_disabled(world: &Harness) {
    let failure = rejected(world, "{}", None).await;
    assert_eq!(proxy_error(&failure).message, STORAGE_DISABLED);
}

fn assert_proxy_error(
    failure: &PatchFailure,
    message: &str,
    error_type: ProxyErrorTypes,
    code: &str,
) {
    let exception = proxy_error(failure);
    assert_eq!(exception.message, message);
    assert_eq!(exception.error_type, error_type.to_string());
    assert_eq!(exception.code, code);
}

async fn no_database() {
    let mut store = FakePatchStore::with_row(stored_row(r#"{"id":"m-1"}"#));
    store.connected = false;
    let world = Harness::new(store);
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch("{}", &mut reload, None::<&TestRouter>)
        .await
        .expect_err("no database client refuses the patch");
    let http = http_failure(&failure);
    assert_eq!(http.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        http.detail,
        HttpDetail::Error(String::from(DB_NOT_CONNECTED))
    );
    assert!(world.store.writes().is_empty(), "nothing is written");
}

async fn storage_disabled() {
    let world = Harness {
        store_model_in_db: false,
        ..Harness::with_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch("{}", &mut reload, None::<&TestRouter>)
        .await
        .expect_err("storage off refuses the patch");
    let exception = proxy_error(&failure);
    assert_eq!(exception.message, STORAGE_DISABLED);
    assert_eq!(
        exception.error_type,
        ProxyErrorTypes::ValidationError.to_string()
    );
    assert_eq!(exception.param, None);
    assert_eq!(exception.code, "400");
    assert!(world.store.writes().is_empty(), "nothing is written");
}

async fn config_only_model() {
    let world = Harness {
        config_model_ids: vec![String::from("m-1")],
        ..Harness::new(FakePatchStore::without_row())
    };
    let failure = rejected(&world, "{}", None).await;
    assert!(world.store.writes().is_empty(), "nothing is written");
    let exception = proxy_error(&failure);
    assert_eq!(exception.message, CONFIG_MODEL);
    assert_eq!(
        exception.error_type,
        ProxyErrorTypes::ValidationError.to_string()
    );
    assert_eq!(exception.code, "400");
}

async fn unknown_model() {
    let world = Harness::new(FakePatchStore::without_row());
    let failure = rejected(&world, "{}", None).await;
    assert_proxy_error(
        &failure,
        "Model m-1 not found on proxy.",
        ProxyErrorTypes::NotFoundError,
        "404",
    );
}

async fn missing_after_write() {
    let mut store = FakePatchStore::with_row(stored_row(r#"{"id":"m-1"}"#));
    store.failure = StoreFailure::MissingAfterWrite;
    let world = Harness::new(store);
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch(
            r#"{"litellm_params":{"temperature":0.2}}"#,
            &mut reload,
            None::<&TestRouter>,
        )
        .await
        .expect_err("an update matching no row answers the 404");
    let exception = proxy_error(&failure);
    assert_eq!(exception.message, "Model m-1 not found on proxy.");
    assert_eq!(exception.code, "404");
    assert_eq!(world.store.writes().len(), 1, "the update ran");
}

async fn unauthorized_patch() {
    let world = Harness {
        caller: plain_user(),
        ..Harness::with_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch("{}", &mut reload, None::<&TestRouter>)
        .await
        .expect_err("a non-admin naming no team is refused");
    let http = http_failure(&failure);
    assert_eq!(http.status, StatusCode::FORBIDDEN);
    match &http.detail {
        HttpDetail::Error(message) => assert!(message.contains("proxy admin"), "{message}"),
        HttpDetail::Message(message) => panic!("the refusal detail is a dict, not {message}"),
    }
    assert!(world.store.writes().is_empty(), "nothing is written");
}

async fn member_marker_restricts_fields() {
    let world = Harness {
        caller: plain_user(),
        ..Harness::with_team_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(
            r#"{"model_name":"hijacked","litellm_params":{"temperature":0.5},"model_info":{"team_id":"team-2","custom":"lost"}}"#,
            &mut reload,
            Some(&TestRouter { refusal: None }),
        )
        .await
        .expect("the member write is stored");
    let writes = world.store.writes();
    assert_eq!(writes.len(), 1);
    let update = &writes[0];
    assert_eq!(
        update.update.model_name, "alias",
        "the member grant discards the rename"
    );
    let info: JsonObject =
        serde_json::from_str(&update.update.model_info).expect("the info decodes");
    assert_eq!(info.get("member_auto_router"), Some(&Json::Bool(true)));
    assert_eq!(info.get("id"), Some(&text("m-1")), "the stored id is kept");
    assert_eq!(
        info.get("db_model"),
        Some(&Json::Bool(false)),
        "the marker carries ModelInfo's db_model default"
    );
    assert_eq!(
        info.get("custom"),
        None,
        "patch model_info fields are dropped"
    );
}

async fn blocked_false_admin_only() {
    let world = Harness {
        caller: plain_user(),
        ..Harness::with_team_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch(
            r#"{"blocked":false}"#,
            &mut reload,
            Some(&TestRouter { refusal: None }),
        )
        .await
        .expect_err("only a proxy admin changes blocked");
    let exception = proxy_error(&failure);
    assert_eq!(exception.error_type, ProxyErrorTypes::AuthError.to_string());
    assert_eq!(exception.param.as_deref(), Some("blocked"));
    assert_eq!(exception.code, "403");
    assert!(world.store.writes().is_empty(), "nothing is written");
}

async fn credential_null_detaches() {
    let world = Harness::new(FakePatchStore::with_row(secret_row()));
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(
            r#"{"litellm_params":{"litellm_credential_name":null}}"#,
            &mut reload,
            None::<&TestRouter>,
        )
        .await
        .expect("an admin detaches the credential");
    let writes = world.store.writes();
    assert_eq!(writes.len(), 1);
    let params: JsonObject =
        serde_json::from_str(&writes[0].update.litellm_params).expect("the params decode");
    assert_eq!(params.get("litellm_credential_name"), None);
    assert_eq!(params.get("model"), Some(&text("openai/gpt-4o")));
}

async fn unknown_credential() {
    let world = Harness {
        policy: FakePolicy {
            credential: Some(CredentialRefusal::NotFound(String::from("missing"))),
            strategy: false,
            marker: MemberMarker::Unchanged,
        },
        ..Harness::with_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch(
            r#"{"litellm_params":{"litellm_credential_name":"missing"}}"#,
            &mut reload,
            None::<&TestRouter>,
        )
        .await
        .expect_err("an unknown credential is refused");
    let exception = proxy_error(&failure);
    assert_eq!(
        exception.error_type,
        ProxyErrorTypes::ValidationError.to_string()
    );
    assert_eq!(exception.param.as_deref(), Some("litellm_credential_name"));
    assert!(
        exception.message.contains("'missing'"),
        "{}",
        exception.message
    );
    assert!(world.store.writes().is_empty(), "nothing is written");
}

async fn aws_session_tag_denied() {
    let world = Harness {
        caller: plain_user(),
        ..Harness::with_team_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch(
            r#"{"litellm_params":{"aws_session_tags":[{"Key":"team","Value":"other"}]}}"#,
            &mut reload,
            Some(&TestRouter { refusal: None }),
        )
        .await
        .expect_err("a member cannot grant session tags");
    let exception = proxy_error(&failure);
    assert_eq!(exception.error_type, ProxyErrorTypes::AuthError.to_string());
    assert_eq!(exception.param.as_deref(), Some("aws_session_tags"));
    assert!(world.store.writes().is_empty(), "nothing is written");
}

async fn strategy_router_denied() {
    let world = Harness {
        policy: FakePolicy {
            credential: None,
            strategy: true,
            marker: MemberMarker::Unchanged,
        },
        ..Harness::with_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch(
            r#"{"litellm_params":{"complexity_router_config":{}}}"#,
            &mut reload,
            None::<&TestRouter>,
        )
        .await
        .expect_err("a strategy-router violation is refused");
    let exception = proxy_error(&failure);
    assert_eq!(
        exception.error_type,
        ProxyErrorTypes::ValidationError.to_string()
    );
    assert_eq!(exception.param.as_deref(), Some("litellm_params.model"));
    assert!(world.store.writes().is_empty(), "nothing is written");
}

async fn http_exception_unchanged() {
    let world = Harness {
        caller: plain_user(),
        ..Harness::with_team_row()
    };
    let router = TestRouter {
        refusal: Some(String::from("the member policy refused")),
    };
    let failure = rejected(&world, "{}", Some(&router)).await;
    let http = http_failure(&failure);
    assert_eq!(http.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        http.detail,
        HttpDetail::Message(String::from(
            "Authentication Error, the member policy refused"
        ))
    );
    assert!(world.store.writes().is_empty(), "nothing is written");
}

async fn proxy_exception_unchanged() {
    let world = Harness {
        caller: plain_user(),
        ..Harness::with_team_row()
    };
    let router = TestRouter { refusal: None };
    let failure = rejected(&world, r#"{"blocked":false}"#, Some(&router)).await;
    assert_proxy_error(
        &failure,
        BLOCKED_ADMIN_ONLY,
        ProxyErrorTypes::AuthError,
        "403",
    );
}

async fn unexpected_error_500() {
    let mut store = FakePatchStore::with_row(stored_row(r#"{"id":"m-1"}"#));
    store.failure = StoreFailure::Read;
    let world = Harness::new(store);
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch("{}", &mut reload, None::<&TestRouter>)
        .await
        .expect_err("a storage failure becomes the outer 500");
    let exception = proxy_error(&failure);
    assert_eq!(exception.message, "Error updating model: the read failed");
    assert_eq!(
        exception.error_type,
        ProxyErrorTypes::InternalServerError.to_string()
    );
    assert_eq!(exception.param, None);
    assert_eq!(exception.code, "500");
}

// ModelInfo.__init__: an integer id becomes its text, and a fractional id is the 422 value error.
#[test]
fn model_info_id_validation() {
    let numeric = decode(br#"{"model_info":{"id":12}}"#).expect("an integer id decodes");
    let info = numeric
        .patch
        .model_info
        .expect("the patch keeps its model_info");
    assert_eq!(info.get("id"), Some(&text("12")));
    let negative = decode(br#"{"model_info":{"id":-1}}"#).expect("a negative id decodes");
    let negative_info = negative
        .patch
        .model_info
        .expect("the patch keeps its model_info");
    assert_eq!(negative_info.get("id"), Some(&text("-1")));
    let fractional = decode(br#"{"model_info":{"id":1.5}}"#);
    assert!(fractional.is_err(), "a fractional id is refused");
}

// FastAPI's response_model renders the row as 200 JSON, and the outer handler renders both HTTPException detail shapes.
#[tokio::test]
async fn response_envelopes() {
    let row = stored_row(r#"{"id":"m-1"}"#);
    let response = UpdatedRow::from(row.dump).into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = object_body(response).await;
    assert_eq!(body.get("model_name"), Some(&text("alias")));

    let message = failure(PatchFailure::Http(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        detail: HttpDetail::Message(String::from("Authentication Error, boom")),
    }));
    assert_eq!(message.status(), StatusCode::BAD_REQUEST);
    let fields = object_body(message).await;
    assert_eq!(
        fields.get("detail"),
        Some(&text("Authentication Error, boom"))
    );

    let error = failure(PatchFailure::Http(HttpFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: HttpDetail::Error(String::from(DB_NOT_CONNECTED)),
    }));
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error_fields = object_body(error).await;
    let Some(Json::Object(detail)) = error_fields.get("detail") else {
        panic!("the error detail is an object");
    };
    assert_eq!(detail.get("error"), Some(&text(DB_NOT_CONNECTED)));
}

#[tokio::test]
async fn patch_preflight() {
    no_database().await;
    storage_disabled().await;
    config_only_model().await;
    unknown_model().await;
    missing_after_write().await;
    unauthorized_patch().await;
    member_marker_restricts_fields().await;
    blocked_false_admin_only().await;
    credential_null_detaches().await;
    unknown_credential().await;
    aws_session_tag_denied().await;
    strategy_router_denied().await;
    http_exception_unchanged().await;
    proxy_exception_unchanged().await;
    unexpected_error_500().await;
}

// ModelInfo(id=None) makes a UUID, so a member write over a row with no stored id still writes one.
#[tokio::test]
async fn member_marker_generates_missing_id() {
    let row = row_of(
        "m-1",
        "alias",
        object(MODEL_PARAMS),
        object(r#"{"team_id":"team-2"}"#),
        false,
    );
    let world = Harness {
        caller: plain_user(),
        ..Harness::new(FakePatchStore::with_row(row))
    };
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch("{}", &mut reload, Some(&TestRouter { refusal: None }))
        .await
        .expect("the member write is stored");
    let writes = world.store.writes();
    let info: JsonObject =
        serde_json::from_str(&writes[0].update.model_info).expect("the info decodes");
    let Some(Json::Text(id)) = info.get("id") else {
        panic!("the marker stores a text id");
    };
    let generated = Uuid::parse_str(id).expect("the generated id is a UUID");
    assert_ne!(generated, Uuid::nil(), "a generated id is never nil");
    assert_eq!(info.get("db_model"), Some(&Json::Bool(false)));
}

// A marker over a non-member write keeps the patch's own model_info and only overwrites member_auto_router.
#[tokio::test]
async fn standard_marker_keeps_patch_model_info() {
    let world = Harness {
        policy: FakePolicy {
            credential: None,
            strategy: false,
            marker: MemberMarker::Set,
        },
        ..Harness::with_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(
            r#"{"model_info":{"custom":"kept"}}"#,
            &mut reload,
            None::<&TestRouter>,
        )
        .await
        .expect("the admin write is stored");
    let writes = world.store.writes();
    let info: JsonObject =
        serde_json::from_str(&writes[0].update.model_info).expect("the info decodes");
    assert_eq!(info.get("custom"), Some(&text("kept")));
    assert_eq!(info.get("member_auto_router"), Some(&Json::Bool(true)));
}

// Without a patch model_info the marker starts from ModelInfo over the stored id, which carries its defaults.
#[tokio::test]
async fn standard_marker_falls_back_to_stored_info() {
    let world = Harness {
        policy: FakePolicy {
            credential: None,
            strategy: false,
            marker: MemberMarker::Set,
        },
        ..Harness::with_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch("{}", &mut reload, None::<&TestRouter>)
        .await
        .expect("the admin write is stored");
    let writes = world.store.writes();
    let info: JsonObject =
        serde_json::from_str(&writes[0].update.model_info).expect("the info decodes");
    assert_eq!(info.get("id"), Some(&text("m-1")));
    assert_eq!(info.get("db_model"), Some(&Json::Bool(false)));
    assert_eq!(info.get("member_auto_router"), Some(&Json::Bool(true)));
}

// STORE_MODEL_IN_DB is OR-ed into the config flag, and the resolved value reaches the PATCH gate.
#[tokio::test]
async fn storage_env_flag_reaches_gate() {
    let lookup: BTreeMap<String, String> =
        BTreeMap::from([("STORE_MODEL_IN_DB".to_owned(), "true".to_owned())]);
    let enabled = ConfigLoader { lookup }
        .load("")
        .expect("the config loads")
        .sections
        .cost_adjustments
        .store_model_in_db;
    assert!(enabled, "the environment turns storage on");
    let world = Harness {
        store_model_in_db: enabled,
        ..Harness::with_row()
    };
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch("{}", &mut reload, None::<&TestRouter>)
        .await
        .expect("the environment flag reaches the gate and lets the patch through");
    let off = Harness {
        store_model_in_db: false,
        ..Harness::with_row()
    };
    rejected_storage_disabled(&off).await;
}

// B8372 turns storage on from a stored general_settings row and debug-logs a failed read without failing the patch.
#[tokio::test]
async fn storage_db_enable_or_debug_failure() {
    let stored_true = stored_settings(Harness::with_row(), r#"{"store_model_in_db":true}"#);
    let mut true_reload = FakeReload::live(&["m-1"]);
    stored_true
        .patch("{}", &mut true_reload, None::<&TestRouter>)
        .await
        .expect("a stored true lets the patch through");
    let text_true = stored_settings(Harness::with_row(), r#"{"store_model_in_db":"TRUE"}"#);
    let mut text_reload = FakeReload::live(&["m-1"]);
    text_true
        .patch("{}", &mut text_reload, None::<&TestRouter>)
        .await
        .expect("the stored text true counts in any case");
    let failing = Harness {
        store_model_in_db: false,
        settings: Some(Err(ConfigError::Json(
            decode_config_json(b"{").expect_err("the broken row is not JSON"),
        ))),
        ..Harness::with_row()
    };
    rejected_storage_disabled(&failing).await;
}

// Only a stored true or "true" enables storage: other strings, numbers and non-object rows keep it off.
#[rstest]
#[case::other_text(r#"{"store_model_in_db":"yes"}"#)]
#[case::number(r#"{"store_model_in_db":1}"#)]
#[case::list("[true]")]
#[tokio::test]
async fn storage_db_non_true_values_keep_storage_off(#[case] row: &str) {
    rejected_storage_disabled(&stored_settings(Harness::with_row(), row)).await;
}

#[tokio::test]
async fn storage_db_missing_row_keeps_storage_off() {
    let absent = Harness {
        store_model_in_db: false,
        settings: Some(Ok(None)),
        ..Harness::with_row()
    };
    rejected_storage_disabled(&absent).await;
}

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres::pinned_rows().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    postgres::failure_effects().await;
}
