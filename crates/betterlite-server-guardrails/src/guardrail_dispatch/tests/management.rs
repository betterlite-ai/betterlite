use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use betterlite_config::sections::guardrail_params::Settings;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_guardrails::guardrail_registry::rows::{
    GuardrailRow, GuardrailRows, GuardrailUpdate, NewGuardrailRow, RowsError,
};
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_server_base::auth_context::testing::master_caller;
use chrono::{DateTime, Utc};
use rstest::rstest;
use tempfile::tempdir;
use tower::ServiceExt as _;

use super::super::classes::GuardrailClasses;
use super::super::live::{ClassPorts, LiveGuardrail};
use super::{PERMISSION, SEMANTIC, TestSecrets, ports, row, runtime};
use crate::guardrails::admin_mutations::review_rows::{ReviewRow, ReviewRows, ReviewRowsError};
use crate::guardrails::admin_mutations::{MutationDatabase, MutationState, routes};

#[derive(Default)]
pub(super) struct TestRows(Mutex<Option<GuardrailRow>>);

impl TestRows {
    fn find<F>(&self, predicate: F) -> Option<GuardrailRow>
    where
        F: FnOnce(&GuardrailRow) -> bool,
    {
        let stored = self.0.lock().unwrap();
        let current = stored.as_ref()?;
        predicate(current).then(|| current.clone())
    }
}

impl GuardrailRows for TestRows {
    fn create(
        &self,
        row: NewGuardrailRow,
    ) -> impl Future<Output = Result<GuardrailRow, RowsError>> + Send {
        let created = GuardrailRow {
            guardrail_id: row.guardrail_id,
            guardrail_name: row.fields.guardrail_name,
            litellm_params: Some(row.fields.litellm_params),
            guardrail_info: Some(row.fields.guardrail_info),
            team_id: None,
            status: "active".to_owned(),
            created_at: Timestamp::Aware(row.created_at.fixed_offset()),
            updated_at: Timestamp::Aware(row.fields.updated_at.fixed_offset()),
        };
        *self.0.lock().unwrap() = Some(created.clone());
        ready(Ok(created))
    }

    fn delete(&self, guardrail_id: &str) -> impl Future<Output = Result<(), RowsError>> + Send {
        let removed = self.0.lock().unwrap().take().unwrap();
        assert_eq!(removed.guardrail_id, guardrail_id);
        ready(Ok(()))
    }

    fn update(
        &self,
        guardrail_id: &str,
        row: GuardrailUpdate,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        let mut stored = self.0.lock().unwrap();
        let current = stored.as_mut().unwrap();
        assert_eq!(current.guardrail_id, guardrail_id);
        current.guardrail_name = row.guardrail_name;
        current.litellm_params = Some(row.litellm_params);
        current.guardrail_info = Some(row.guardrail_info);
        current.updated_at = Timestamp::Aware(row.updated_at.fixed_offset());
        let updated = stored.clone();
        drop(stored);
        ready(Ok(updated))
    }

    fn find_active(&self) -> impl Future<Output = Result<Vec<GuardrailRow>, RowsError>> + Send {
        ready(Ok(self.0.lock().unwrap().iter().cloned().collect()))
    }

    fn find_by_id(
        &self,
        guardrail_id: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Ok(self.find(|row| row.guardrail_id == guardrail_id)))
    }

    fn find_by_name(
        &self,
        guardrail_name: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Ok(self.find(|row| row.guardrail_name == guardrail_name)))
    }
}

struct NoReviews;

impl ReviewRows for NoReviews {
    fn find_unique(
        &self,
        _guardrail_id: &str,
    ) -> impl Future<Output = Result<Option<ReviewRow>, ReviewRowsError>> + Send {
        ready(Ok(None))
    }

    fn set_status(
        &self,
        _guardrail_id: &str,
        _status: &str,
        _now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), ReviewRowsError>> + Send {
        ready(Ok(()))
    }
}

fn app(held: &Arc<GuardrailRuntime<TestRows>>) -> Router {
    routes(MutationState {
        database: Some(MutationDatabase {
            runtime: Arc::clone(held),
            review_rows: Arc::new(NoReviews),
        }),
    })
}

async fn write(application: Router, method: Method, path: &str, params: &str) -> Response {
    let payload =
        format!(r#"{{"guardrail":{{"guardrail_name":"managed","litellm_params":{params}}}}}"#);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .extension(master_caller())
        .body(Body::from(payload))
        .unwrap();
    application.oneshot(request).await.unwrap()
}

fn missing_endpoints() -> ClassPorts {
    let mut settings = ports();
    settings.secrets = Arc::new(TestSecrets {
        presidio: false,
        vendor: false,
    });
    settings
}

const PRESIDIO: &str = r#"{"guardrail":"presidio","mode":"pre_call"}"#;
const NO_ANONYMIZER: &str = r#"{"guardrail":"presidio","mode":"pre_call","presidio_analyzer_api_base":"https://example.test"}"#;
const XEC: &str = r#"{"guardrail":"xecguard","mode":"pre_call"}"#;

fn missing_recognizers() -> String {
    let directory = tempdir().unwrap();
    let path = serde_json::to_string(&directory.path().join("missing.json")).unwrap();
    format!(r#"{{"guardrail":"presidio","mode":"pre_call","presidio_ad_hoc_recognizers":{path}}}"#)
}

#[rstest]
#[case::recognizers(ports(), missing_recognizers(), "Presidio")]
#[case::analyzer(missing_endpoints(), PRESIDIO.to_owned(), "Presidio")]
#[case::anonymizer(missing_endpoints(), NO_ANONYMIZER.to_owned(), "Presidio")]
#[case::xecguard(ports(), XEC.to_owned(), "XecGuard")]
#[tokio::test]
async fn classes_startup_stops_on_constructor_exception(
    #[case] settings: ClassPorts,
    #[case] params: String,
    #[case] provider: &str,
) {
    let (held, _store) = runtime(settings);
    let config = Settings {
        guardrails: vec![row("broken", &params)],
        rejected: Vec::new(),
    };
    let error = start_from_config(&held, &config).await.unwrap_err();
    assert!(error.to_string().contains(provider));
    assert!(held.handler().read().await.guardrail_ids().next().is_none());
}

#[rstest]
#[case::recognizers(ports(), missing_recognizers())]
#[case::analyzer(missing_endpoints(), PRESIDIO.to_owned())]
#[case::anonymizer(missing_endpoints(), NO_ANONYMIZER.to_owned())]
#[case::xecguard(ports(), XEC.to_owned())]
#[tokio::test]
async fn classes_create_keeps_row_on_constructor_exception(
    #[case] settings: ClassPorts,
    #[case] params: String,
) {
    let (held, _store) = runtime(settings);
    let response = write(app(&held), Method::POST, "/guardrails", &params).await;
    assert_eq!(response.status(), StatusCode::OK);
    let stored = held.registry().get_all_guardrails_from_db().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].guardrail_name, "managed");
    assert!(held.handler().read().await.guardrail_ids().next().is_none());
}

#[rstest]
#[case::semantic(SEMANTIC.to_owned(), "SemanticGuard requires llm_router")]
#[case::recognizers(missing_recognizers(), "Presidio")]
#[case::xecguard(XEC.to_owned(), "XecGuard")]
#[tokio::test]
async fn classes_failed_update_returns_422_and_restores_guardrail(
    #[case] params: String,
    #[case] reason: &str,
) {
    let (held, store) = runtime(ports());
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let created = write(app(&held), Method::POST, "/guardrails", PERMISSION).await;
    assert_eq!(created.status(), StatusCode::OK);
    let previous = held.registry().get_all_guardrails_from_db().await.unwrap();
    let id = previous[0].guardrail_id.as_deref().unwrap();
    let path = format!("/guardrails/{id}");
    let response = write(app(&held), Method::PUT, &path, &params).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert!(String::from_utf8(bytes.to_vec()).unwrap().contains(reason));
    let restored = held
        .registry()
        .get_guardrail_by_id_from_db(id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.litellm_params.guardrail, "tool_permission");
    assert_eq!(
        held.handler()
            .read()
            .await
            .get_guardrail_by_id(id)
            .unwrap()
            .litellm_params
            .guardrail,
        "tool_permission"
    );
    let active = classes.by_name("managed").await.unwrap();
    assert!(matches!(active.as_ref(), LiveGuardrail::ToolPermission(_)));
}

#[tokio::test]
async fn classes_semantic_create_has_no_startup_router() {
    let (held, _store) = runtime(ports());
    let response = write(app(&held), Method::POST, "/guardrails", SEMANTIC).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        held.registry()
            .get_all_guardrails_from_db()
            .await
            .unwrap()
            .is_empty()
    );
}
