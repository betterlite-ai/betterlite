#![cfg(test)]

use super::{EnvError, UserEnvironment, references_user_env};
use crate::mcp::upstream_auth::Headers;
use crate::mcp::upstream_client::ports::UserEnvReader;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp_user_env_vars::error::UserEnvVarsError;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::server_record::MCPServer;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::advance;

#[derive(Default)]
struct Reader {
    calls: Mutex<Vec<(String, String)>>,
    replies: Mutex<Vec<Result<Headers, UserEnvVarsError>>>,
}
impl UserEnvReader for Reader {
    fn read<'call>(
        &'call self,
        user_id: &'call str,
        server_id: &'call str,
    ) -> Pin<Box<dyn Future<Output = Result<Headers, UserEnvVarsError>> + Send + 'call>> {
        self.calls
            .lock()
            .unwrap()
            .push((user_id.to_owned(), server_id.to_owned()));
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| Ok(Headers::new()));
        Box::pin(async move { reply })
    }
}
fn auth(user: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_id".to_owned(),
        JsonData::String(user.to_owned()),
    )])))
    .unwrap()
}
fn server() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"s","name":"name","transport":"http","static_headers":{"A":"${USER}","B":"${GLOBAL}","C":"${STALE}"},"env_vars":[{"name":"USER","scope":"user"},{"name":"UNUSED","scope":"user"},{"name":"GLOBAL","scope":"global","value":"admin"},{"name":"GLOBAL","scope":"user"},{"name":"STALE","scope":"global","value":""}]}"#).unwrap()
}

#[tokio::test(start_paused = true)]
async fn cache_ttl_refresh_and_invalidation() {
    let reader = Arc::new(Reader::default());
    let cache = cache_for(
        Some(Arc::<Reader>::clone(&reader)),
        Arc::new(TokioClock),
        None,
    );
    let record = server();
    let user = auth("alice");
    cache
        .load_user_env(&record, Some(&user), false)
        .await
        .unwrap();
    advance(Duration::from_secs(59)).await;
    cache
        .load_user_env(&record, Some(&user), false)
        .await
        .unwrap();
    assert_eq!(reader.calls.lock().unwrap().len(), 1);
    advance(Duration::from_secs(1)).await;
    cache
        .load_user_env(&record, Some(&user), false)
        .await
        .unwrap();
    cache
        .load_user_env(&record, Some(&user), true)
        .await
        .unwrap();
    cache.invalidate_user_env("bob", "s");
    cache
        .load_user_env(&record, Some(&user), false)
        .await
        .unwrap();
    assert_eq!(reader.calls.lock().unwrap().len(), 3);
    cache.invalidate_user_env("alice", "s");
    cache
        .load_user_env(&record, Some(&user), false)
        .await
        .unwrap();
    assert_eq!(reader.calls.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn globals_override_users_and_missing_values_refresh() {
    let reader = Arc::new(Reader::default());
    reader.replies.lock().unwrap().push(Ok(Headers::from([
        ("USER".to_owned(), SecretString::from("fresh")),
        ("GLOBAL".to_owned(), SecretString::from("stale")),
        ("STALE".to_owned(), SecretString::from("not-user-scoped")),
    ])));
    reader.replies.lock().unwrap().push(Ok(Headers::new()));
    let cache = cache_for(
        Some(Arc::<Reader>::clone(&reader)),
        Arc::new(TokioClock),
        None,
    );
    let record = server();
    assert!(references_user_env(&record));
    let headers = cache
        .static_headers(&record, Some(&auth("alice")), true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(headers["A"].expose_secret(), "fresh");
    assert_eq!(headers["B"].expose_secret(), "admin");
    assert_eq!(headers["C"].expose_secret(), "${STALE}");
    assert_eq!(reader.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn missing_values_and_database_errors_are_distinct() {
    let reader = Arc::new(Reader::default());
    let cache = cache_for(
        Some(Arc::<Reader>::clone(&reader)),
        Arc::new(TokioClock),
        Some("https://proxy".to_owned()),
    );
    let record = server();
    let user = auth("alice");
    let error = cache
        .static_headers(&record, Some(&user), true)
        .await
        .unwrap_err();
    let EnvError::Missing(details) = error else {
        panic!("expected missing variables")
    };
    assert_eq!(details.missing, ["USER"]);
    assert_eq!(details.server_id, "s");
    assert_eq!(details.server_name.as_deref(), Some("name"));
    assert_eq!(
        details.setup_url,
        "https://proxy/ui/mcp-servers?fill_env_vars=s"
    );
    assert_eq!(reader.calls.lock().unwrap().len(), 2);
    cache.invalidate_user_env("alice", "s");
    reader
        .replies
        .lock()
        .unwrap()
        .push(Err(UserEnvVarsError::MissingValues));
    assert!(matches!(
        cache
            .static_headers(&record, Some(&user), true)
            .await
            .unwrap_err(),
        EnvError::Database(UserEnvVarsError::MissingValues)
    ));
}

#[tokio::test]
async fn global_coverage_avoids_user_reads() {
    let cache = cache_for(None, Arc::new(TokioClock), None);
    let mut record = server();
    record.fields.static_headers = Some(BTreeMap::from([("A".to_owned(), "${GLOBAL}".to_owned())]));
    assert_eq!(
        cache
            .static_headers(&record, Some(&auth("alice")), true)
            .await
            .unwrap()
            .unwrap()["A"]
            .expose_secret(),
        "admin"
    );
    record.fields.static_headers = None;
    assert!(!references_user_env(&record));
    assert!(
        cache
            .static_headers(&record, None, true)
            .await
            .unwrap()
            .is_none()
    );
}

fn cache_for(
    reader: Option<Arc<dyn UserEnvReader>>,
    clock: Arc<TokioClock>,
    proxy_base_url: Option<String>,
) -> UserEnvironment {
    UserEnvironment {
        reader,
        clock,
        proxy_base_url,
        cache: Mutex::new(IndexMap::new()),
    }
}

#[tokio::test(start_paused = true)]
async fn cache_evicts_oldest_write_at_capacity() {
    let reader = Arc::new(Reader::default());
    let cache = cache_for(
        Some(Arc::<Reader>::clone(&reader)),
        Arc::new(TokioClock),
        None,
    );
    let mut record = server();
    let principal = auth("alice");
    fill_cache_to_capacity(&cache, &mut record, &principal).await;
    assert_eq!(reader.calls.lock().unwrap().len(), 4096);
    record.fields.server_id = "0".to_owned();
    cache
        .load_user_env(&record, Some(&principal), false)
        .await
        .unwrap();
    assert_eq!(reader.calls.lock().unwrap().len(), 4096);
    cache
        .load_user_env(&record, Some(&principal), true)
        .await
        .unwrap();
    record.fields.server_id = "4096".to_owned();
    cache
        .load_user_env(&record, Some(&principal), false)
        .await
        .unwrap();
    record.fields.server_id = "0".to_owned();
    cache
        .load_user_env(&record, Some(&principal), false)
        .await
        .unwrap();
    assert_eq!(reader.calls.lock().unwrap().len(), 4098);
    record.fields.server_id = "1".to_owned();
    cache
        .load_user_env(&record, Some(&principal), false)
        .await
        .unwrap();
    assert_eq!(reader.calls.lock().unwrap().len(), 4099);
}

#[tokio::test]
async fn empty_globals_fall_back_to_users_and_missing_names_sort() {
    let reader = Arc::new(Reader::default());
    let cache = cache_for(
        Some(Arc::<Reader>::clone(&reader)),
        Arc::new(TokioClock),
        None,
    );
    let record: MCPServer = serde_json::from_str(r#"{"server_id":"sorted","name":"name","server_name":"display","transport":"http","static_headers":{"A":"${Z} ${A}"},"env_vars":[{"name":"Z","scope":"user"},{"name":"A","scope":"user"},{"name":"Z","scope":"global","value":""}]}"#).unwrap();
    let principal = auth("alice");
    reader.replies.lock().unwrap().push(Ok(Headers::from([(
        "Z".to_owned(),
        SecretString::from(""),
    )])));
    let error = cache
        .static_headers(&record, Some(&principal), true)
        .await
        .unwrap_err();
    let EnvError::Missing(details) = error else {
        panic!("expected missing variables")
    };
    assert_eq!(details.missing, ["A", "Z"]);
    assert_eq!(details.server_name.as_deref(), Some("display"));
    reader.replies.lock().unwrap().push(Ok(Headers::from([
        ("A".to_owned(), SecretString::from("alpha")),
        ("Z".to_owned(), SecretString::from("zulu")),
    ])));
    let headers = cache
        .static_headers(&record, Some(&principal), true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(headers["A"].expose_secret(), "zulu alpha");
    assert_eq!(reader.calls.lock().unwrap().len(), 3);
}

async fn fill_cache_to_capacity(
    cache: &UserEnvironment,
    record: &mut MCPServer,
    principal: &UserAPIKeyAuth,
) {
    for index in 0_u32..4096 {
        record.fields.server_id = index.to_string();
        cache
            .load_user_env(record, Some(principal), false)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn absent_users_do_not_read_database() {
    let reader = Arc::new(Reader::default());
    let cache = cache_for(
        Some(Arc::<Reader>::clone(&reader)),
        Arc::new(TokioClock),
        None,
    );
    let record = server();
    assert!(
        cache
            .load_user_env(&record, None, true)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        cache
            .load_user_env(&record, Some(&auth("")), true)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(reader.calls.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn unavailable_database_is_best_effort_only_for_listing() {
    let record = server();
    let user = auth("alice");
    let unavailable = cache_for(None, Arc::new(TokioClock), None);
    assert!(matches!(
        unavailable
            .static_headers(&record, Some(&user), true)
            .await
            .unwrap_err(),
        EnvError::NoDatabase
    ));
    let listed = unavailable
        .static_headers(&record, Some(&user), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(listed["A"].expose_secret(), "${USER}");
    assert_eq!(listed["B"].expose_secret(), "admin");
}
