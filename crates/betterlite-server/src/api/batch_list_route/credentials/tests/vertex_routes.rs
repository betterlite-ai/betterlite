#![cfg(test)]

mod batches;
mod catalog;
mod file_reads;
mod support;
mod uploads;
mod vector_stores;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use axum::{Extension, Router};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::vertex_service_bindings::deployment_fields;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::{parts::RouterParts, router::ProxyRouter};
use futures_util::future::join;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::sleep;

use self::support::{FILES, Scenario, boot, call, finish_upstream, upstream};
use crate::api::batch_list_route::credentials::text_field;
use crate::api::batch_list_route::{self, BatchListRouteState};
use crate::auth_context::testing::caller_through_key_stage;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const CREDENTIALS: &str = "
general_settings: {master_key: sk-live}
credential_list:
  - credential_name: named
    credential_info: {}
    credential_values: {vertex_project: named-project, vertex_location: us-east1, vertex_credentials: 'NAMED'}
model_list:
";

// the oracle case's service account under another client_email, so the self-signed bearer token names the account
fn account(config: &str, placeholder: &str, name: &str) -> String {
    let source = FILES.replace("{{upstream}}", "http://127.0.0.1:1");
    let (case, _) = parse_view::<Scenario>(&source).unwrap();
    let loaded = ConfigLoader { lookup: case.env }
        .load(&case.config)
        .unwrap();
    let fields = deployment_fields(&loaded, 0).unwrap();
    let document = text_field(&fields, "vertex_credentials").unwrap();
    let email = format!("{name}@{name}.iam.gserviceaccount.com");
    let signed = document.replace("oracle@oracle-project.iam.gserviceaccount.com", &email);
    config.replace(placeholder, &signed)
}

fn signer(captured: &Captured) -> String {
    let (_, bearer) = captured.head.split_once("Bearer ").unwrap();
    let token = bearer.split_whitespace().next().unwrap();
    let claims = token.split('.').nth(1).unwrap();
    String::from_utf8(URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap()
}

fn page(project: &str, job: &str) -> Vec<u8> {
    let name = format!("projects/{project}/locations/us-central1/batchPredictionJobs/{job}");
    let body = format!(
        r#"{{"batchPredictionJobs":[{{"name":"{name}","state":"JOB_STATE_RUNNING","createTime":"2024-01-01T00:00:00.000000Z"}}],"nextPageToken":"next"}}"#
    );
    reply("200 OK", &[], &body)
}

// a deployment row normalized the way startup rows are
fn donor_row(config: &str, entry: &str) -> DeploymentSpec {
    let donor = boot(&Scenario {
        config: format!("{config}{entry}"),
        env: BTreeMap::new(),
    });
    donor.shared.router.get().unwrap().catalog_snapshot().models[0].clone()
}

// a deployment the running router gains after the routes were built
fn add_after_startup(server: &ServerState, config: &str, entry: &str) {
    let row = donor_row(config, entry);
    let live = server.shared.router.get().unwrap();
    let mut catalog = live.catalog_snapshot();
    Arc::make_mut(&mut catalog).push(row);
    *live.catalog.write().unwrap() = catalog;
}

// the fixture's finish blocks on a TCP connect and a thread join, so it runs off the async worker
async fn finished(server: Serving<Vec<Captured>>) -> Vec<Captured> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

// the running router's catalog with the row under the entry's id replaced by the entry
fn replace_after_startup(server: &ServerState, config: &str, entry: &str) {
    let row = donor_row(config, entry);
    let live = server.shared.router.get().unwrap();
    let mut catalog = DeploymentCatalog::default();
    for kept in &live.catalog_snapshot().models {
        if kept.id() != row.id() {
            catalog.push(kept.clone());
        }
    }
    catalog.push(row);
    *live.catalog.write().unwrap() = Arc::new(catalog);
}

// one Vertex row; the info text after the id may carry more model_info keys
fn vertex(group: &str, info: &str, base: &str, extra: &str) -> String {
    format!(
        "  - model_name: {group}\n    litellm_params: {{model: vertex_ai/gemini-2.5-flash, api_base: '{base}', vertex_location: us-central1, {extra}}}\n    model_info: {{id: {info}}}\n"
    )
}

async fn list(gateway: Router, query: &str, status: StatusCode) -> String {
    let request = Request::get(format!("/v1/batches?{query}"))
        .header("authorization", "Bearer sk-live")
        .body(Body::empty())
        .unwrap();
    call(gateway, request, status).await
}

#[tokio::test]
async fn live_batch_model() {
    let openai = r#"{"object":"list","data":[],"first_id":null,"last_id":null,"has_more":false}"#;
    let answers = vec![page("named-project", "777"), reply("200 OK", &[], openai)];
    let upstream = serve_each(answers).unwrap();
    let base = format!("http://{}", upstream.address);
    let config = account(CREDENTIALS, "NAMED", "named");
    let seed = format!(
        "  - {{model_name: seed, litellm_params: {{model: openai/gpt-4o, api_base: '{base}/v1', api_key: sk-seed}}, model_info: {{id: seed-id}}}}\n"
    );
    let server = boot(&Scenario {
        config: format!("{config}{seed}"),
        env: BTreeMap::new(),
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    let late = format!(
        "  - model_name: late\n    litellm_params: {{model: vertex_ai/gemini-2.5-flash, api_base: '{base}', litellm_credential_name: named, vertex_project: inline-project, vertex_location: us-central1, vertex_credentials: 'INLINE'}}\n    model_info: {{id: late-id}}\n"
    );
    add_after_startup(&server, &config, &account(&late, "INLINE", "inline"));
    let body = list(gateway.clone(), "model=late", StatusCode::OK).await;
    assert!(
        body.contains(r#""id":"batch_bGl0ZWxsbTo3Nzc7bW9kZWwsbGF0ZQ""#),
        "{body}"
    );
    // a non-Vertex row the router selects keeps its startup transport credentials
    list(gateway, "model=seed", StatusCode::OK).await;
    let calls = finished(upstream).await;
    assert_eq!(calls.len(), 2);
    assert!(
        calls[1].line.starts_with("GET /v1/batches"),
        "{}",
        calls[1].line
    );
    assert!(calls[1].head.contains("Bearer sk-seed"));
    let path = "/projects/named-project/locations/us-east1/batchPredictionJobs";
    assert!(calls[0].line.contains(path), "{}", calls[0].line);
    let claims = signer(&calls[0]);
    assert!(claims.contains("named@named.iam"), "{claims}");
    assert!(!claims.contains("inline@"), "{claims}");
}

#[tokio::test]
async fn live_batch_targets() {
    let active = serve(page("active-project", "701"), Duration::ZERO).unwrap();
    let late = serve(page("named-project", "702"), Duration::ZERO).unwrap();
    let inactive = serve(page("inactive-project", "700"), Duration::ZERO).unwrap();
    let row = |id: &str, server: &Serving, extra: &str| {
        format!(
            "  - model_name: fleet\n    litellm_params: {{model: vertex_ai/gemini-2.5-flash, api_base: 'http://{}', vertex_location: us-central1, {extra}}}\n    model_info: {{id: {id}{}}}\n",
            server.address,
            if id == "inactive" {
                ", supported_environments: [development]"
            } else {
                ""
            }
        )
    };
    let startup = format!(
        "{}{}",
        row(
            "inactive",
            &inactive,
            "vertex_project: inactive-project, vertex_credentials: 'INACTIVE'"
        ),
        row(
            "active",
            &active,
            "vertex_project: active-project, vertex_credentials: 'ACTIVE'"
        ),
    );
    let config = account(CREDENTIALS, "NAMED", "named");
    let rows = account(
        &account(&startup, "INACTIVE", "inactive"),
        "ACTIVE",
        "active",
    );
    let env = BTreeMap::from([("LITELLM_ENVIRONMENT".to_owned(), "production".to_owned())]);
    let server = boot(&Scenario {
        config: format!("{config}{rows}"),
        env,
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    add_after_startup(
        &server,
        &config,
        &row("late", &late, "litellm_credential_name: named"),
    );
    let body = list(gateway, "target_model_names=fleet", StatusCode::OK).await;
    let first = body.find(r#""id":"701""#).unwrap();
    assert!(body.find(r#""id":"702""#).unwrap() > first, "{body}");
    let own = upstream(active).await;
    assert!(
        own.line.contains("/projects/active-project/"),
        "{}",
        own.line
    );
    assert!(signer(&own).contains("active@active.iam"));
    // the named credential fills the project the row left unset, and the row's own location stays
    let named = upstream(late).await;
    let path = "/projects/named-project/locations/us-central1/";
    assert!(named.line.contains(path), "{}", named.line);
    assert!(signer(&named).contains("named@named.iam"));
    let unused = finish_upstream(inactive).await;
    assert!(matches!(unused, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::model("model=fleet")]
#[case::target("target_model_names=fleet")]
#[tokio::test]
async fn live_batch_missing_router(#[case] query: &str) {
    let unused = serve(page("named-project", "800"), Duration::ZERO).unwrap();
    let base = format!("http://{}", unused.address);
    let row = vertex(
        "fleet",
        "configured",
        &base,
        "litellm_credential_name: named",
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&account(&format!("{CREDENTIALS}{row}"), "NAMED", "named"))
    .unwrap();
    let server = state_for(&config);
    assert_eq!(server.executor.deployments.len(), 1);
    assert!(server.shared.router.get().is_none());
    let gateway = router(server, Router::new(), Router::new());
    let body = list(gateway, query, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(body.contains("No LLM router configured"), "{body}");
    assert!(body.contains(r#""type":"internal_server_error""#), "{body}");
    assert!(body.contains(r#""param":null"#), "{body}");
    assert!(body.contains(r#""code":"500""#), "{body}");
    assert!(matches!(
        finish_upstream(unused).await,
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn live_batch_late_router() {
    let vertex_up = serve(page("named-project", "801"), Duration::ZERO).unwrap();
    let config = account(CREDENTIALS, "NAMED", "named");
    let server = boot(&Scenario {
        config: config.replace("model_list:\n", "model_list: []\n"),
        env: BTreeMap::new(),
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    let absent = StatusCode::INTERNAL_SERVER_ERROR;
    list(gateway.clone(), "model=late", absent).await;
    let live = &server.shared;
    let construction = RouterConstruction::read(&live.live_secrets.lookup, &live.environment).await;
    let parts = RouterParts::from_config(&server.config, false, construction);
    assert!(live.router.install(ProxyRouter::build(parts).unwrap()));
    let base = format!("http://{}", vertex_up.address);
    let entry = vertex("late", "late-id", &base, "litellm_credential_name: named");
    add_after_startup(&server, &config, &entry);
    list(gateway, "model=late", StatusCode::OK).await;
    let seen = upstream(vertex_up).await;
    assert!(
        seen.line.contains("/projects/named-project/"),
        "{}",
        seen.line
    );
    assert!(signer(&seen).contains("named@named.iam"));
}

#[tokio::test]
async fn live_batch_twin_id() {
    let answers = vec![page("north-project", "811"), page("north-project", "812")];
    let north_up = serve_each(answers).unwrap();
    let config = account(CREDENTIALS, "NAMED", "named");
    let base = format!("http://{}", north_up.address);
    let fields = "vertex_project: north-project, vertex_credentials: 'NORTH'";
    let north = account(&vertex("north", "twin", &base, fields), "NORTH", "north");
    let server = boot(&Scenario {
        config: format!("{config}{north}"),
        env: BTreeMap::new(),
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    // another group pushes the same explicit id later, so the id map now names its row
    let other = "vertex_project: south-project, vertex_credentials: 'SOUTH'";
    let south = vertex("south", "twin", "http://127.0.0.1:1", other);
    add_after_startup(&server, &config, &account(&south, "SOUTH", "south"));
    list(gateway.clone(), "model=north", StatusCode::OK).await;
    let body = list(gateway, "target_model_names=north", StatusCode::OK).await;
    assert!(body.contains(r#""id":"812""#), "{body}");
    let calls = finished(north_up).await;
    assert!(
        calls
            .iter()
            .all(|seen| signer(seen).contains("north@north.iam"))
    );
}

const RED_TEAM: &str = r#"{"team_id":"red"}"#;

#[rstest]
#[case::paused("fleet", "blocked: true", "open", RED_TEAM)]
#[case::paused_alias("crew", "blocked: true", "open", RED_TEAM)]
#[case::paused_group("pool", "blocked: true", "open", RED_TEAM)]
#[case::other_team("fleet", "team_id: blue", "open", RED_TEAM)]
#[case::other_team_alias("crew", "team_id: blue", "open, team_id: red", RED_TEAM)]
#[case::other_team_group("pool", "team_id: blue", "open, team_id: red", RED_TEAM)]
#[case::no_team("fleet", "team_id: blue", "open", "{}")]
#[tokio::test]
async fn live_batch_target_routes(
    #[case] target: &str,
    #[case] denied: &str,
    #[case] allowed: &str,
    #[case] key: &str,
) {
    let private = serve(page("private-project", "821"), Duration::ZERO).unwrap();
    let open = serve(page("open-project", "823"), Duration::ZERO).unwrap();
    let routing = "router_settings:\n  model_group_alias: {crew: fleet}\n  routing_groups:\n    - {group_name: pool, models: [fleet], routing_strategy: simple-shuffle}\n";
    let first = vertex(
        "fleet",
        &format!("private, {denied}"),
        &format!("http://{}", private.address),
        "vertex_project: private-project, vertex_credentials: 'PRIVATE'",
    );
    let second = vertex(
        "fleet",
        allowed,
        &format!("http://{}", open.address),
        "vertex_project: open-project, vertex_credentials: 'OPEN'",
    );
    let both = format!("{first}{second}");
    let rows = account(&account(&both, "PRIVATE", "private"), "OPEN", "open");
    let server = boot(&Scenario {
        config: format!("{routing}{CREDENTIALS}{rows}"),
        env: BTreeMap::new(),
    });
    let gateway = authenticated_batches(&server, key);
    let query = format!("target_model_names={target}");
    let body = list(gateway.clone(), &query, StatusCode::OK).await;
    assert!(!body.contains(r#""id":"821""#), "{body}");
    assert!(body.contains(r#""id":"823""#), "{body}");
    assert!(signer(&upstream(open).await).contains("open@open.iam"));
    list(gateway, "model=private", StatusCode::BAD_REQUEST).await;
    let unused = finish_upstream(private).await;
    assert!(matches!(unused, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn live_batch_owned_id() {
    let owned = serve(page("named-project", "825"), Duration::ZERO).unwrap();
    let row = vertex(
        "fleet",
        "owned, team_id: red",
        &format!("http://{}", owned.address),
        "litellm_credential_name: named",
    );
    let server = boot(&Scenario {
        config: account(&format!("{CREDENTIALS}{row}"), "NAMED", "named"),
        env: BTreeMap::new(),
    });
    let gateway = authenticated_batches(&server, RED_TEAM);
    list(gateway, "model=owned", StatusCode::OK).await;
    assert!(signer(&upstream(owned).await).contains("named@named.iam"));
}

#[tokio::test]
async fn live_batch_targets_concurrent() {
    let slow = serve(page("slow-project", "831"), Duration::from_millis(3000)).unwrap();
    let quick = serve(page("quick-project", "832"), Duration::ZERO).unwrap();
    let impostor = serve(page("impostor-project", "833"), Duration::ZERO).unwrap();
    let config = account(CREDENTIALS, "NAMED", "named");
    let rows = format!(
        "{}{}",
        vertex(
            "fleet",
            "slow",
            &format!("http://{}", slow.address),
            "vertex_project: slow-project, vertex_credentials: 'SLOW'"
        ),
        vertex(
            "fleet",
            "quick",
            &format!("http://{}", quick.address),
            "vertex_project: quick-project, vertex_credentials: 'QUICK'"
        ),
    );
    let server = boot(&Scenario {
        config: format!(
            "{config}{}",
            account(&account(&rows, "SLOW", "slow"), "QUICK", "quick")
        ),
        env: BTreeMap::new(),
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    let swapped = vertex(
        "fleet",
        "quick",
        &format!("http://{}", impostor.address),
        "vertex_project: impostor-project, vertex_credentials: 'IMPOSTOR'",
    );
    let swap = async {
        sleep(Duration::from_millis(1000)).await;
        // the catalog changes while the slow row still waits, and the quick row already had its request
        replace_after_startup(&server, &config, &account(&swapped, "IMPOSTOR", "impostor"));
        upstream(quick).await
    };
    let listing = list(gateway, "target_model_names=fleet", StatusCode::OK);
    let (body, seen) = join(listing, swap).await;
    let (slow_job, quick_job) = (body.find(r#""id":"831""#), body.find(r#""id":"832""#));
    assert!(slow_job.unwrap() < quick_job.unwrap(), "{body}");
    assert!(signer(&seen).contains("quick@quick.iam"));
    assert!(signer(&upstream(slow).await).contains("slow@slow.iam"));
    let unused = finish_upstream(impostor).await;
    assert!(matches!(unused, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn live_batch_provider_swap() {
    let retired = serve(page("retired-project", "841"), Duration::ZERO).unwrap();
    let decoy = serve(page("decoy-project", "842"), Duration::ZERO).unwrap();
    let config = account(CREDENTIALS, "NAMED", "named");
    let base = format!("http://{}", retired.address);
    let fields = "vertex_project: retired-project, vertex_credentials: 'RETIRED'";
    let shift = account(
        &vertex("shift", "swap", &base, fields),
        "RETIRED",
        "retired",
    );
    // an OpenAI startup row of another id sits first, so only an exact id and provider match may answer
    let other = format!(
        "  - {{model_name: other, litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-other}}, model_info: {{id: other-id}}}}\n",
        decoy.address
    );
    let server = boot(&Scenario {
        config: format!("{config}{other}{shift}"),
        env: BTreeMap::new(),
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    // the same id now names an OpenAI row, and the startup Vertex transport row never answers for it
    let openai = "  - {model_name: shift, litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-swap}, model_info: {id: swap}}\n";
    replace_after_startup(&server, &config, openai);
    list(gateway.clone(), "model=shift", StatusCode::BAD_REQUEST).await;
    let body = list(gateway, "target_model_names=shift", StatusCode::OK).await;
    assert!(body.contains(r#""data":[]"#), "{body}");
    let unused = finish_upstream(retired).await;
    assert!(matches!(unused, Err(FixtureError::NoRequest)));
    let untouched = finish_upstream(decoy).await;
    assert!(matches!(untouched, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn live_batch_twin_openai() {
    let openai = r#"{"object":"list","data":[],"first_id":null,"last_id":null,"has_more":false}"#;
    let first = serve(reply("200 OK", &[], openai), Duration::ZERO).unwrap();
    let second = serve(reply("200 OK", &[], openai), Duration::ZERO).unwrap();
    let row = |group: &str, server: &Serving, key: &str| {
        format!(
            "  - {{model_name: {group}, litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: {key}}}, model_info: {{id: shared}}}}\n",
            server.address
        )
    };
    let alias = "router_settings:\n  model_group_alias: {crew: one}\n";
    let config = format!("{alias}{CREDENTIALS}");
    let server = boot(&Scenario {
        config: format!("{config}{}", row("one", &first, "sk-one")),
        env: BTreeMap::new(),
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    // a second OpenAI group takes the same explicit id later, with another account
    add_after_startup(&server, CREDENTIALS, &row("two", &second, "sk-two"));
    list(gateway.clone(), "model=two", StatusCode::BAD_REQUEST).await;
    list(gateway.clone(), "model=shared", StatusCode::BAD_REQUEST).await;
    let empty = list(gateway.clone(), "target_model_names=two", StatusCode::OK).await;
    assert!(empty.contains(r#""data":[]"#), "{empty}");
    // the alias lists the first group's row, which keeps its startup transport
    list(gateway, "target_model_names=crew", StatusCode::OK).await;
    let seen = upstream(first).await;
    assert!(seen.line.starts_with("GET /v1/batches"), "{}", seen.line);
    assert!(seen.head.contains("Bearer sk-one"), "{}", seen.line);
    let unused = finish_upstream(second).await;
    assert!(matches!(unused, Err(FixtureError::NoRequest)));
}

fn openai_listeners(count: usize) -> Serving<Vec<Captured>> {
    let empty = r#"{"object":"list","data":[],"first_id":null,"last_id":null,"has_more":false}"#;
    serve_each(vec![reply("200 OK", &[], empty); count]).unwrap()
}

fn openai_route(rows: &str, server: &Serving<Vec<Captured>>) -> Router {
    let target = format!("http://{}/v1", server.address);
    let config = format!("general_settings: {{master_key: sk-live}}\nmodel_list:\n{rows}");
    let env = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-default".to_owned())]);
    let gateway = boot(&Scenario {
        config: config.replace("BASE", &target),
        env,
    });
    router(gateway, Router::new(), Router::new())
}

#[tokio::test]
async fn live_batch_explicit_key() {
    let upstream = openai_listeners(3);
    let rows = "
  - model_name: first
    litellm_params: {model: openai/gpt-4o, api_base: BASE}
    model_info: {id: shared}
  - model_name: second
    litellm_params: {model: openai/gpt-4o, api_base: BASE, api_key: sk-second}
    model_info: {id: shared}
";
    let gateway = openai_route(rows, &upstream);
    list(gateway.clone(), "model=first", StatusCode::OK).await;
    list(gateway.clone(), "model=second", StatusCode::OK).await;
    list(gateway, "target_model_names=second", StatusCode::OK).await;
    let calls = finished(upstream).await;
    assert!(calls[0].head.contains("Bearer sk-default"));
    assert!(calls[1].head.contains("Bearer sk-second"));
    assert!(calls[2].head.contains("Bearer sk-second"));
}

#[tokio::test]
async fn live_batch_same_group_accounts() {
    let upstream = openai_listeners(3);
    let rows = "
  - model_name: fleet
    litellm_params: {model: openai/gpt-4o, api_base: BASE, api_key: sk-first}
    model_info: {id: shared}
  - model_name: fleet
    litellm_params: {model: openai/gpt-4o, api_base: BASE, api_key: sk-other}
    model_info: {id: shared}
";
    let gateway = openai_route(rows, &upstream);
    list(gateway.clone(), "model=shared", StatusCode::OK).await;
    list(gateway, "target_model_names=fleet", StatusCode::OK).await;
    let calls = finished(upstream).await;
    assert!(calls[0].head.contains("Bearer sk-other"));
    let targets = &calls[1..];
    assert!(
        targets
            .iter()
            .any(|call| call.head.contains("Bearer sk-first"))
    );
    assert!(
        targets
            .iter()
            .any(|call| call.head.contains("Bearer sk-other"))
    );
}

#[tokio::test]
async fn live_batch_openai_wildcard() {
    let upstream = openai_listeners(2);
    let rows = "
  - model_name: 'fleet-*'
    litellm_params: {model: 'openai/*', api_base: BASE, api_key: sk-pattern}
    model_info: {id: pattern}
";
    let gateway = openai_route(rows, &upstream);
    list(gateway.clone(), "model=fleet-gpt-4o", StatusCode::OK).await;
    list(gateway, "target_model_names=fleet-gpt-4o", StatusCode::OK).await;
    let calls = finished(upstream).await;
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|call| call.head.contains("Bearer sk-pattern"))
    );
}

#[tokio::test]
async fn live_batch_openai_group_members() {
    let upstream = openai_listeners(2);
    let rows = "
  - model_name: team
    litellm_params: {model: openai/gpt-4o, api_base: BASE, api_key: sk-team}
    model_info: {id: shared}
router_settings:
  model_group_alias: {alias: pool}
  routing_groups:
    - {group_name: pool, models: [team], routing_strategy: simple-shuffle}
";
    let gateway = openai_route(rows, &upstream);
    list(gateway.clone(), "target_model_names=pool", StatusCode::OK).await;
    list(gateway, "target_model_names=alias", StatusCode::OK).await;
    let calls = finished(upstream).await;
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|call| call.head.contains("Bearer sk-team"))
    );
}

// Keep independent auth lookups outside the measured interval between target expansion and dispatch.
fn authenticated_batches(server: &Arc<ServerState>, key: &str) -> Router {
    Router::new()
        .route("/v1/batches", get(batch_list_route::list))
        .layer(Extension(caller_through_key_stage(key)))
        .with_state(Arc::new(BatchListRouteState::new(server)))
}

#[tokio::test]
async fn live_batch_inference_reload() {
    let body = r#"{"object":"list","data":[{"id":"batch_before","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1700000000}],"first_id":"batch_before","last_id":"batch_before","has_more":false}"#;
    let listener = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-live}}
model_list:
  - model_name: 'openai/*'
    litellm_params: {{model: 'openai/*', api_base: 'http://{}/v1', api_key: sk-before}}
    model_info: {{id: pattern}}
",
        listener.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let server = state_for(&config);
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let mut live = ProxyRouter::build(parts).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&reads);
    // The first answer expands the bare name. A second lookup would see the reloaded map.
    live.inferred = Box::new(move |name| {
        if name != "gpt-4o" {
            return None;
        }
        let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
        Some(if first { "openai" } else { "bedrock" }.to_owned())
    });
    assert!(server.shared.router.install(live));
    let gateway = authenticated_batches(&server, "{}");
    let result = list(gateway, "target_model_names=gpt-4o", StatusCode::OK).await;
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert!(result.contains(r#""id":"batch_before""#), "{result}");
    assert!(upstream(listener).await.head.contains("Bearer sk-before"));
}
