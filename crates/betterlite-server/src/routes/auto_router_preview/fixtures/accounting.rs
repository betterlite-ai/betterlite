use super::{JsonObject, ServerState, http::send};
use crate::{
    app::{inference::router_completion::tests::install_router, spend},
    routes::{chat::call_hooks::tests::drain_tasks, tests::CatalogDatabase},
    routing::strategy_registration::install_with_classifier,
    spend::startup::tests::runtime_over,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::{
    database_replica::stores::RoutedStores, spend_queues::entity::SpendUpdateTransactions,
};
use betterlite_http_fixture::{
    error::FixtureError, reply::reply, request::Request, server::serve_each,
};
use betterlite_models::key_digest::hashing::hash_token;
use futures_util::{
    FutureExt as _,
    future::{Either, select},
};
use std::time::Duration;
use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::timeout,
};

pub(super) const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
pub(super) const MEMBER: &str = r#"{"user_id":"member","user_role":"internal_user","api_key":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#;
const CHAT: &str = r#"{"id":"answer","model":"gpt-4o-mini","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"{\"tier\":\"COMPLEX\"}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":5,"total_tokens":105}}"#;
const VECTOR: &str = r#"{"object":"list","model":"text-embedding-3-small","data":[{"object":"embedding","index":0,"embedding":[1.0,0.0]}],"usage":{"prompt_tokens":100,"total_tokens":100}}"#;
pub(super) const CLASSIFY: &str =
    r#""classifier_type":"llm","classifier_llm_config":{"model":"judge"}"#;
pub(super) const EMBED: &str = r#""semantic_keyword_matching":true,"embedding_model":"vectors","keyword_tier_rules":[{"keywords":["architecture"],"tier":"COMPLEX"}]"#;
const ROWS: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id, user_role) VALUES ('member','internal_user');
INSERT INTO "LiteLLM_VerificationToken" (token,user_id,models) VALUES
('0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef','member','{}'),
('unrelated','member','{}');
INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles, team_member_permissions, models, spend, max_budget)
VALUES ('t', '[{"user_id":"member","role":"user"}]', ARRAY['/auto_router/manage'], ARRAY['small','large','judge','vectors'], 0, 1)
"#;

async fn drain(state: &ServerState) -> SpendUpdateTransactions {
    drain_tasks(state).await;
    let shared = &state.shared;
    shared.client.tracker.close();
    shared.client.tracker.wait().await;
    if let Some(producer) = shared.spend_producer.get() {
        producer.drain().await;
    }
    let runtime = shared.spend_runtime.get().unwrap();
    runtime.sender.lock().unwrap().take();
    runtime.shutdown_signal.cancel();
    runtime.tasks.close();
    runtime.tasks.wait().await;
    runtime.entity.flush_aggregated_transactions().unwrap()
}

async fn gateway(db: &CatalogDatabase, endpoint: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        r#"
general_settings: {{master_key: sk-preview-master, database_url: "{}"}}
router_settings: {{num_retries: 0}}
model_list:
  - model_name: judge
    litellm_params: {{model: openai/gpt-4o-mini, api_base: http://{endpoint}/v1, api_key: sk-fake, input_cost_per_token: 0.000001, output_cost_per_token: 0.000002}}
  - model_name: vectors
    model_info: {{mode: embedding}}
    litellm_params: {{model: openai/text-embedding-3-small, api_base: http://{endpoint}/v1, api_key: sk-fake, input_cost_per_token: 0.000001}}
  - model_name: small
    litellm_params: {{model: openai/gpt-4o-mini, api_key: sk-small, api_base: http://{endpoint}/v1}}
  - model_name: large
    litellm_params: {{model: openai/gpt-4o, api_key: sk-large, api_base: http://{endpoint}/v1}}
"#,
        db.url()
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let stores = RoutedStores::writer_only(Arc::new(db.pool.store()));
    let state = runtime_over(&config, BTreeMap::new(), Some(stores));
    assert!(install_router(&state, false));
    spend::start(&state).await;
    install_with_classifier(&state, None).await.unwrap();
    state
}

pub(super) struct Observation {
    pub(super) status: u16,
    pub(super) body: JsonObject,
    pub(super) traffic: Result<Vec<Request>, FixtureError>,
    pub(super) spend: SpendUpdateTransactions,
}

pub(super) enum Scenario {
    Allowed,
    Exhausted,
    QueryFailure,
}

pub(super) async fn member(mode: &str, scenario: Scenario) -> Observation {
    let db = CatalogDatabase::open(8).await;
    db.execute(ROWS).await;
    if matches!(scenario, Scenario::Exhausted) {
        db.execute(r#"UPDATE "LiteLLM_TeamTable" SET spend=2 WHERE team_id='t'"#)
            .await;
    }
    let config = format!(
        r#"{{{mode},"tiers":{{"SIMPLE":"small","MEDIUM":"small","COMPLEX":"large","REASONING":"large"}}}},"team_id":"t""#
    );
    let replies = replies_for(mode, scenario);
    Box::pin(observe(db, MEMBER, &config, replies)).await
}

pub(super) async fn admin() -> Observation {
    let owner = hash_token("sk-owner");
    let other = hash_token("sk-unrelated");
    let sql = format!(
        r#"
    INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('preview-owner','proxy_admin');
    INSERT INTO "LiteLLM_VerificationToken" (token,user_id,models) VALUES
    ('{owner}','preview-owner','{{}}'), ('{other}','preview-owner','{{}}')"#
    );
    let db = CatalogDatabase::open(8).await;
    db.execute(&sql).await;
    let actor =
        format!(r#"{{"user_id":"preview-owner","user_role":"proxy_admin","api_key":"{owner}"}}"#);
    let config = format!(
        r#"{{{CLASSIFY},"tiers":{{"SIMPLE":"small","MEDIUM":"small","COMPLEX":"large","REASONING":"large"}}}}"#
    );
    let replies = replies_for(CLASSIFY, Scenario::Allowed);
    Box::pin(observe(db, &actor, &config, replies)).await
}

fn replies_for(mode: &str, scenario: Scenario) -> Vec<Vec<u8>> {
    let answer = |body| reply("200 OK", &[("content-type", "application/json")], body);
    if matches!(scenario, Scenario::QueryFailure) {
        let body =
            r#"{"error":{"message":"embedding unavailable","type":"invalid_request_error"}}"#;
        let error = reply(
            "400 Bad Request",
            &[("content-type", "application/json")],
            body,
        );
        vec![answer(VECTOR), answer(VECTOR), error]
    } else if mode == EMBED {
        vec![answer(VECTOR); 3]
    } else {
        vec![answer(CHAT)]
    }
}

async fn observe(
    db: CatalogDatabase,
    actor: &str,
    config: &str,
    replies: Vec<Vec<u8>>,
) -> Observation {
    let provider = serve_each(replies).unwrap();
    let state = Box::pin(gateway(&db, provider.address)).await;
    let (status, body) = Box::pin(send(&state, actor, config)).await;
    let spend = drain(&state).await;
    let traffic = tokio::task::spawn_blocking(move || provider.finish())
        .await
        .unwrap();
    drop(state);
    db.close().await;
    Observation {
        status,
        body,
        traffic,
        spend,
    }
}

async fn started(listener: &TcpListener) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut line = [0_u8; 25];
    stream.read_exact(&mut line).await.unwrap();
    assert!(line.starts_with(b"POST /v1/chat/completions"));
    stream
}

const STALLED: &str = r#"{"classifier_type":"llm","classifier_llm_config":{"model":"judge","timeout_ms":60000},"tiers":{"SIMPLE":"small","COMPLEX":"large"}},"team_id":"t""#;

async fn stalled() -> (CatalogDatabase, TcpListener, Arc<ServerState>) {
    let db = CatalogDatabase::open(8).await;
    db.execute(ROWS).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = Box::pin(gateway(&db, listener.local_addr().unwrap())).await;
    (db, listener, state)
}

pub(super) async fn interrupted() -> (SpendUpdateTransactions, bool, usize) {
    let (db, listener, state) = Box::pin(stalled()).await;
    let request = Box::pin(send(&state, MEMBER, STALLED));
    let Either::Right((stream, pending)) = select(request, Box::pin(started(&listener))).await
    else {
        panic!("request finished before classifier started");
    };
    drop(pending);
    let mut limited = stream.take(0x0010_0000);
    let mut buffer = Vec::new();
    timeout(Duration::from_secs(5), limited.read_to_end(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    let spent = drain(&state).await;
    let later = listener.accept().now_or_never().is_some();
    drop(state);
    db.close().await;
    (spent, later, buffer.len())
}

pub(super) async fn revoked() -> (u16, JsonObject) {
    let (db, listener, state) = Box::pin(stalled()).await;
    let request = Box::pin(send(&state, MEMBER, STALLED));
    let Either::Right((mut stream, pending)) = select(request, Box::pin(started(&listener))).await
    else {
        panic!("request finished before classifier started");
    };
    db.execute(r#"UPDATE "LiteLLM_TeamTable" SET members_with_roles='[]' WHERE team_id='t'"#)
        .await;
    let answer = reply("200 OK", &[("content-type", "application/json")], CHAT);
    stream.write_all(&answer).await.unwrap();
    let result = pending.await;
    let _spend = drain(&state).await;
    drop(state);
    db.close().await;
    result
}
