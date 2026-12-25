#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the boundary test states every parser and validation limit together"
)]

use std::collections::BTreeMap;
use std::fs;
use std::future::pending;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::{deployments, parse, parse_request_settings, resolve, scope};
use crate::api::request_intake::IntakeCaller;
use crate::routes::tests::state_for;
use axum::extract::FromRequestParts as _;
use axum::http::Request;
use betterlite_auth::auth_context_sources::router_settings::MAX_ROUTER_SETTINGS_BYTES;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_models::decisions::Json;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_inference::router_weights::Invalid;
use betterlite_server_management::router_weight_references::reference::{
    RouterWeightDeployment, validate_weight_reference,
};
use betterlite_server_management::router_weight_references::settings::validate_settings_weights;
use deadpool_postgres::{Manager, Pool};
use futures_util::future::abortable;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_postgres::NoTls;

const CONFIG: &str = "model_list:
- model_name: g
  litellm_params: {model: openai/gpt-4, weight: 1}
  model_info: {id: a}
- model_name: g
  litellm_params: {model: openai/gpt-4o}
  model_info: {id: b}
router_settings: {model_group_alias: {alias: g}, weights: {g: {b: 1}}}";

#[rstest]
#[case::configured("{}", "a")]
#[case::clear(r#"{"weights":{}}"#, "a")]
#[case::empty_group(r#"{"weights":{"g":{}}}"#, "a")]
#[case::none_eligible(r#"{"weights":{"g":{"a":0,"missing":1}}}"#, "a")]
#[case::invalid_saved(r#"{"weights":{"g":{"a":-1,"b":1}}}"#, "a")]
#[case::wrong_group(r#"{"weights":{"h":{"b":1}}}"#, "a")]
#[case::precedence(r#"{"weights":{"g":{"a":0,"b":0.25}}}"#, "b")]
#[tokio::test]
async fn router_weights_behaviors(#[case] saved: &str, #[case] expected: &str) {
    let lookup = BTreeMap::new();
    let state = state_for(&ConfigLoader { lookup }.load(CONFIG).unwrap());
    let mut auth = master_caller();
    let fields = serde_json::from_str(&format!(r#"{{"router_settings":{saved}}}"#)).unwrap();
    auth.principal.source_key.0 = Some(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap());
    let mut parts = Request::new(()).into_parts().0;
    parts.extensions.insert(auth);
    parts.extensions.insert(Arc::clone(&state));
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let choice = scope(&caller, Some("alias")).await;
    assert_eq!(choice.pick(&state.executor).unwrap().model_id, expected);
}

#[tokio::test]
async fn router_weights_boundaries() {
    assert!(matches!(parse(b"!"), Err(Invalid::Json(_))));
    let boolean = parse(br#"{"weights":{"g":{"a":false}}}"#);
    assert!(matches!(boolean, Err(Invalid::Settings(_))));
    let raw = |pad: usize| {
        format!(
            r#"{{"weights":{{"public":{{"dep":1}}}},"pad":"{}"}}"#,
            "x".repeat(pad)
        )
    };
    let base = raw(0).len();
    let at_limit_pad = MAX_ROUTER_SETTINGS_BYTES - base;
    let at_limit = raw(at_limit_pad);
    assert_eq!(at_limit.len(), MAX_ROUTER_SETTINGS_BYTES);
    let at_body = format!(r#"{{"team_id":"red","router_settings":{at_limit}}}"#);
    parse_request_settings(at_body.as_bytes()).unwrap();
    parse_request_settings(br#"{"router_settings":{"weights":{"g":{"a":false}}}}"#).unwrap();
    let over = raw(at_limit_pad + 1);
    assert_eq!(over.len(), MAX_ROUTER_SETTINGS_BYTES + 1);
    let over_body = format!(r#"{{"team_id":"red","router_settings":{over}}}"#);
    assert!(matches!(
        parse_request_settings(over_body.as_bytes()),
        Err(Invalid::TooLarge)
    ));
    let yaml = "model_list:
- model_name: private
  litellm_params: {model: openai/gpt-4}
  model_info: {id: dep, team_id: red, team_public_model_name: public}";
    let lookup = BTreeMap::new();
    let state = state_for(&ConfigLoader { lookup }.load(yaml).unwrap());
    let other = resolve("public", Some(&state.config), None, Some("blue"));
    assert_eq!(other.model, "public");
    let choice = resolve("public", Some(&state.config), None, Some("red"));
    assert_eq!(choice.pick(&state.executor).unwrap().model_id, "dep");
    let set = deployments(&state).unwrap();
    let row = &set.catalog.models[set.catalog.id_index["dep"]];
    let deployment = RouterWeightDeployment {
        model_name: row.model_name.clone(),
        model_info: serde_json::to_value(&row.model_info)
            .and_then(serde_json::from_value)
            .unwrap(),
    };
    validate_weight_reference("public", "dep", Some("red"), None, Some(&deployment)).unwrap();
    let error = validate_weight_reference("public", "dep", Some("blue"), None, Some(&deployment))
        .unwrap_err();
    assert_eq!(error.status_code().unwrap().as_u16(), 400);
    let settings: Json = serde_json::from_str(r#"{"weights":{"public":{"dep":1}}}"#).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (started, observed) = oneshot::channel();
    let mut server = JoinSet::new();
    server.spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut length = [0_u8; 4];
        if stream.read_exact(&mut length).await.is_err() {
            return;
        }
        let packet = usize::try_from(u32::from_be_bytes(length)).unwrap_or_default();
        let mut startup = vec![0_u8; packet.saturating_sub(4)];
        if stream.read_exact(&mut startup).await.is_err() {
            return;
        }
        if stream
            .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
            .await
            .is_err()
        {
            return;
        }
        let mut command = [0_u8; 1];
        if stream.read_exact(&mut command).await.is_err() {
            return;
        }
        if started.send(()).is_err() {
            return;
        }
        pending::<()>().await;
    });
    let connection: tokio_postgres::Config = format!("postgresql://user:password@{address}/db")
        .parse()
        .unwrap();
    let pool = Pool::builder(Manager::new(connection, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let store = PostgresStore { pool: Some(pool) };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: &store,
        reader: &store,
        availability: &availability,
    };
    let models = ModelRepository::new(
        Some(client),
        redis_config_change_publisher::<TableError>(None),
        None,
        StoredCipher {
            settings: state.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
    );
    let (validation, stop) = abortable(validate_settings_weights(
        Some(&settings),
        Some("red"),
        Some(&models),
        Some(&set.catalog),
    ));
    let cancel = async {
        timeout(Duration::from_secs(5), observed)
            .await
            .expect("the validation query starts")
            .expect("the server sees the query");
        stop.abort();
    };
    let ((), outcome) = tokio::join!(cancel, validation);
    let Err(_aborted) = outcome else {
        panic!("the cancelled validation resolved instead of stopping");
    };
    server.abort_all();
    let invalid: Json = serde_json::from_str(r#"{"weights":{"public":{"dep":0}}}"#).unwrap();
    let rejected = validate_settings_weights(Some(&invalid), Some("red"), None, Some(&set.catalog))
        .await
        .unwrap_err();
    assert_eq!(rejected.status_code().unwrap().as_u16(), 400);
    let unavailable =
        validate_settings_weights(Some(&settings), Some("red"), None, Some(&set.catalog))
            .await
            .unwrap_err();
    assert_eq!(unavailable.status_code().unwrap().as_u16(), 503);
}

#[rstest]
fn replays_the_weights_corpus(#[files("fuzz/corpus/weights/*")] path: PathBuf) {
    let _parsed = parse(&fs::read(path).unwrap());
}
