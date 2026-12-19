#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::sso_types::records::DefaultTeamSsoParams;
use betterlite_config::microsoft_group_sync::{Settings as GraphSettings, load_graph_settings};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http::proxy::ProxiedClient;
use rstest::rstest;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::team_create::error::TeamCreateError;
use crate::team_request_contracts::create::NewTeamRequest;

use super::MAX_GRAPH_API_PAGES;
use super::decode::{
    decode_microsoft_graph_page, decode_service_principal_page, directory_group_ids,
};
use super::defaults::{TeamDefaults, cast_default_team_params};
use super::error::GraphSyncError;
use super::service::{GraphSync, read_assignments};
use super::teams::{SsoTeamService, sso_handler_caller};

mod postgres;

fn json(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the fixture is JSON")
}

fn object(text: &str) -> BTreeMap<String, JsonData> {
    let JsonData::Object(fields) = json(text) else {
        panic!("the fixture is an object");
    };
    fields
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    target: String,
    authorization: Option<String>,
    content_type: Option<String>,
}

#[derive(Clone)]
struct Reply {
    status: u16,
    body: String,
}

fn page(body: &str) -> Reply {
    Reply {
        status: 200,
        body: body.to_owned(),
    }
}

fn failure(status: u16, body: &str) -> Reply {
    Reply {
        status,
        body: body.to_owned(),
    }
}

#[derive(Clone)]
struct PeerHandle {
    base: String,
    replies: Arc<Mutex<VecDeque<Reply>>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

struct Peer {
    handle: PeerHandle,
    base: String,
    _server: JoinSet<()>,
}

async fn peer(replies: Vec<Reply>) -> Peer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = PeerHandle {
        base: base.clone(),
        replies: Arc::new(Mutex::new(VecDeque::from(replies))),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let router = Router::new().fallback(answer).with_state(handle.clone());
    let mut server = JoinSet::new();
    server.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Peer {
        handle,
        base,
        _server: server,
    }
}

async fn answer(State(handle): State<PeerHandle>, request: Request) -> Response {
    let seen = Seen {
        target: request.uri().to_string(),
        authorization: header_text(request.headers(), &header::AUTHORIZATION),
        content_type: header_text(request.headers(), &header::CONTENT_TYPE),
    };
    let reply = handle
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| failure(500, "{}"));
    handle.seen.lock().unwrap().push(seen);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    (
        StatusCode::from_u16(reply.status).unwrap(),
        headers,
        reply.body.replace("{base}", &handle.base),
    )
        .into_response()
}

fn header_text(headers: &HeaderMap, name: &header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn transport() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn settings(base: &str, service_principal_id: Option<&str>) -> GraphSettings {
    GraphSettings {
        graph_api_base_url: base.to_owned(),
        service_principal_id: service_principal_id.map(str::to_owned),
        default_team_params: None,
    }
}

struct Run<'run> {
    base: &'run str,
    service_principal_id: Option<&'run str>,
    defaults: Option<TeamDefaults<'run>>,
    service: &'run dyn SsoTeamService,
    token: Option<&'run SecretString>,
}

async fn run_membership(case: Run<'_>) -> Vec<String> {
    let transport = transport();
    let settings = settings(case.base, case.service_principal_id);
    let sync = GraphSync {
        transport: &transport,
        settings: &settings,
        defaults: case.defaults,
        teams: case.service,
    };
    sync.get_user_groups_from_graph_api(case.token).await
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CreatedTeam {
    team_id: String,
    team_alias: Option<String>,
    key_alias: Option<String>,
}

#[derive(Default)]
struct FakeTeams {
    has_database: bool,
    existing: BTreeSet<String>,
    failed_lookup: Option<String>,
    failed_create: Option<String>,
    created: Mutex<Vec<CreatedTeam>>,
    requested: Mutex<Vec<JsonData>>,
}

fn teams_with_database() -> FakeTeams {
    FakeTeams {
        has_database: true,
        existing: BTreeSet::new(),
        failed_lookup: None,
        failed_create: None,
        created: Mutex::new(Vec::new()),
        requested: Mutex::new(Vec::new()),
    }
}

fn injected_failure() -> GraphSyncError {
    GraphSyncError::Team(TeamCreateError::Http {
        status: 500,
        message: String::from("injected failure"),
    })
}

fn caller_text(caller: &UserAPIKeyAuth, field: &str) -> Option<String> {
    let document = serde_json::to_string(caller).expect("the caller is serializable");
    let JsonData::Object(fields) = serde_json::from_str(&document).expect("the caller document")
    else {
        panic!("a caller document");
    };
    match fields.get(field) {
        Some(JsonData::String(text)) => Some(text.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

#[async_trait]
impl SsoTeamService for FakeTeams {
    fn has_database(&self) -> bool {
        self.has_database
    }

    async fn team_exists(&self, team_id: &str) -> Result<bool, GraphSyncError> {
        if self.failed_lookup.as_deref() == Some(team_id) {
            return Err(injected_failure());
        }
        Ok(self.existing.contains(team_id))
    }

    async fn create_team(
        &self,
        request: &NewTeamRequest,
        caller: &UserAPIKeyAuth,
    ) -> Result<(), GraphSyncError> {
        let team_id = request.team.team_id.clone().unwrap_or_default();
        if self.failed_create.as_deref() == Some(team_id.as_str()) {
            return Err(injected_failure());
        }
        self.created.lock().unwrap().push(CreatedTeam {
            team_id,
            team_alias: request.team.team_alias.clone(),
            key_alias: caller_text(caller, "key_alias"),
        });
        self.requested.lock().unwrap().push(request.raw.clone());
        Ok(())
    }
}

#[test]
fn the_directory_page_renames_the_odata_keys() {
    let response = decode_microsoft_graph_page(
        br##"{"@odata.context":"ctx","@odata.nextLink":"next","value":[{"@odata.type":"#microsoft.graph.group","id":"g1","deletedDateTime":"2026-01-01T00:00:00Z","description":"a group","displayName":"Group One","roleTemplateId":"role-1"}]}"##,
    )
    .unwrap();
    assert_eq!(response.odata_context.as_deref(), Some("ctx"));
    assert_eq!(response.odata_next_link.as_deref(), Some("next"));
    let value = response.value.expect("the value list");
    assert_eq!(value.len(), 1);
    let object = &value[0];
    assert_eq!(object.odata_type.as_deref(), Some("#microsoft.graph.group"));
    assert_eq!(object.id.as_deref(), Some("g1"));
    assert_eq!(
        object.deleted_date_time.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(object.description.as_deref(), Some("a group"));
    assert_eq!(object.display_name.as_deref(), Some("Group One"));
    assert_eq!(object.role_template_id.as_deref(), Some("role-1"));
}

#[test]
fn a_directory_page_without_a_value_list_has_an_empty_one() {
    let response = decode_microsoft_graph_page(b"{}").unwrap();
    assert_eq!(response.value, Some(Vec::new()));
    assert!(directory_group_ids(&response).is_empty());
}

#[test]
fn a_null_id_is_skipped_and_duplicates_are_kept() {
    let response = decode_microsoft_graph_page(
        br#"{"value":[{"id":null},{"id":""},{"id":"g1"},{"id":"g1"}]}"#,
    )
    .unwrap();
    assert_eq!(directory_group_ids(&response), vec!["", "g1", "g1"]);
}

#[test]
fn a_directory_page_that_is_not_an_object_is_an_error() {
    decode_microsoft_graph_page(b"not json").unwrap_err();
    decode_microsoft_graph_page(b"[]").unwrap_err();
    decode_microsoft_graph_page(br#"{"value":null}"#).unwrap_err();
}

#[test]
fn the_assignment_page_keeps_only_group_assignments() {
    let page = decode_service_principal_page(
        br#"{"@odata.nextLink":"next","value":[{"principalType":"User","principalId":"u1"},{"principalType":"Group","principalId":null,"principalDisplayName":"Broken"},{"principalType":"Group","principalId":"g1","principalDisplayName":"Group One"}]}"#,
    )
    .unwrap();
    assert_eq!(page.odata_next_link.as_deref(), Some("next"));
    assert_eq!(page.group_ids, vec![None, Some(String::from("g1"))]);
    assert_eq!(page.teams.len(), 2);
    assert_eq!(page.teams[0].principal_id, None);
    assert_eq!(
        page.teams[0].principal_display_name.as_deref(),
        Some("Broken")
    );
    assert_eq!(page.teams[1].principal_id.as_deref(), Some("g1"));
}

#[test]
fn an_assignment_page_without_a_value_list_has_an_empty_one() {
    let page = decode_service_principal_page(b"{}").unwrap();
    assert!(page.group_ids.is_empty());
    assert!(page.teams.is_empty());
}

#[test]
fn an_assignment_page_that_is_not_an_object_is_an_error() {
    decode_service_principal_page(b"not json").unwrap_err();
    decode_service_principal_page(b"[]").unwrap_err();
    decode_service_principal_page(br#"{"value":null}"#).unwrap_err();
}

#[test]
fn dictionary_defaults_are_copied_and_the_group_id_wins() {
    let defaults = object(
        r#"{
            "team_id": "configured",
            "team_alias": "Configured",
            "models": ["gpt-4o"],
            "max_budget": 12.5,
            "budget_duration": "30d",
            "metadata": {"owner": "sso"}
        }"#,
    );
    let request = cast_default_team_params(
        "group-1",
        Some("Group One"),
        Some(TeamDefaults::Dictionary(&defaults)),
    )
    .unwrap();
    assert_eq!(request.team.team_id.as_deref(), Some("group-1"));
    assert_eq!(request.team.team_alias.as_deref(), Some("Group One"));
    assert_eq!(request.team.models, vec!["gpt-4o"]);
    assert_eq!(request.team.budget_duration.as_deref(), Some("30d"));
    assert_eq!(
        request
            .team
            .metadata
            .as_ref()
            .and_then(|fields| fields.get("owner")),
        Some(&JsonData::String(String::from("sso")))
    );
    assert_eq!(
        defaults.get("team_id"),
        Some(&JsonData::String(String::from("configured")))
    );
    assert_eq!(
        defaults.get("team_alias"),
        Some(&JsonData::String(String::from("Configured")))
    );
}

#[test]
fn numeric_env_defaults_reach_the_team_request() {
    let source = "litellm_settings:\n  default_team_params:\n    tpm_limit: os.environ/TEAM_TPM\n";
    let lookup = BTreeMap::from([(String::from("TEAM_TPM"), String::from("120"))]);
    let settings = load_graph_settings(source, &lookup).expect("the settings load");
    let defaults = settings.default_team_params.expect("the defaults");
    let request = cast_default_team_params(
        "group-5",
        Some("Group Five"),
        Some(TeamDefaults::Dictionary(&defaults)),
    )
    .unwrap();
    assert_eq!(request.team.tpm_limit, Some(120));
}

#[test]
fn typed_defaults_overlay_every_declared_field_after_the_dump() {
    let defaults = DefaultTeamSsoParams {
        models: vec![String::from("gpt-4o")],
        max_budget: None,
        budget_duration: Some(String::from("30d")),
        tpm_limit: Some(100),
        rpm_limit: None,
        team_member_permissions: Some(vec![String::from("/key/generate")]),
        organization_id: Some(String::from("org-1")),
    };
    let request = cast_default_team_params(
        "group-2",
        Some("Group Two"),
        Some(TeamDefaults::Typed(&defaults)),
    )
    .unwrap();
    let JsonData::Object(fields) = &request.raw else {
        panic!("a team request document");
    };
    assert_eq!(
        fields.get("team_id"),
        Some(&JsonData::String(String::from("group-2")))
    );
    assert_eq!(fields.get("models"), Some(&json(r#"["gpt-4o"]"#)));
    assert_eq!(fields.get("rpm_limit"), Some(&JsonData::Null));
    assert_eq!(fields.get("max_budget"), Some(&JsonData::Null));
    assert_eq!(
        fields.get("budget_duration"),
        Some(&JsonData::String(String::from("30d")))
    );
    assert_eq!(fields.get("tpm_limit"), Some(&json("100")));
    assert_eq!(
        fields.get("organization_id"),
        Some(&JsonData::String(String::from("org-1")))
    );
}

#[test]
fn typed_defaults_keep_an_explicit_null_duration_key() {
    let defaults = DefaultTeamSsoParams::default();
    let request =
        cast_default_team_params("group-3", None, Some(TeamDefaults::Typed(&defaults))).unwrap();
    let JsonData::Object(fields) = &request.raw else {
        panic!("a team request document");
    };
    assert_eq!(fields.get("budget_duration"), Some(&JsonData::Null));
    assert_eq!(fields.get("team_member_permissions"), Some(&JsonData::Null));
    assert_eq!(fields.get("team_alias"), Some(&JsonData::Null));
}

#[test]
fn a_request_without_defaults_names_only_the_group() {
    let request = cast_default_team_params("group-4", None, None).unwrap();
    let JsonData::Object(fields) = &request.raw else {
        panic!("a team request document");
    };
    assert_eq!(fields.len(), 2);
    assert_eq!(
        fields.get("team_id"),
        Some(&JsonData::String(String::from("group-4")))
    );
}

#[test]
fn the_sso_caller_carries_the_pinned_alias() {
    let caller = sso_handler_caller().unwrap();
    assert_eq!(
        caller_text(&caller, "key_alias").as_deref(),
        Some("litellm.MicrosoftSSOHandler")
    );
    assert_eq!(caller_text(&caller, "token").as_deref(), Some(""));
}

#[tokio::test]
async fn membership_pages_are_followed_and_duplicate_ids_are_kept() {
    let server = peer(vec![
        page(r#"{"value":[{"id":"a"},{"id":"a"}],"@odata.nextLink":"{base}/memberOf?page=2"}"#),
        page(r#"{"value":[{"id":"b"}]}"#),
    ])
    .await;
    let token = SecretString::from(String::from("token-1"));
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: None,
        defaults: None,
        service: &service,
        token: Some(&token),
    })
    .await;
    assert_eq!(groups, vec!["a", "a", "b"]);
    let seen = server.handle.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].target, "/me/memberOf");
    assert_eq!(seen[1].target, "/memberOf?page=2");
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer token-1"));
    assert_eq!(seen[0].content_type, None);
}

#[tokio::test]
async fn an_absent_token_sends_no_authorization_header() {
    let server = peer(vec![page(r#"{"value":[{"id":"g1"}]}"#)]).await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: None,
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1"]);
    assert_eq!(server.handle.seen.lock().unwrap()[0].authorization, None);
}

#[tokio::test]
async fn an_absent_token_sends_no_authorization_header_for_assignments() {
    let server = peer(vec![
        page(r#"{"value":[{"principalType":"Group","principalId":"g1"}]}"#),
        page(r#"{"value":[{"id":"g1"}]}"#),
    ])
    .await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1"]);
    let seen = server.handle.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].authorization, None);
}

#[tokio::test]
async fn the_membership_traversal_stops_after_two_hundred_pages() {
    let replies: Vec<Reply> = (0..MAX_GRAPH_API_PAGES)
        .map(|index| {
            page(&format!(
                r#"{{"value":[{{"id":"g{index}"}}],"@odata.nextLink":"{{base}}/next"}}"#
            ))
        })
        .collect();
    let server = peer(replies).await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: None,
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups.len(), MAX_GRAPH_API_PAGES);
    assert_eq!(
        server.handle.seen.lock().unwrap().len(),
        MAX_GRAPH_API_PAGES
    );
}

#[tokio::test]
async fn the_assignment_traversal_stops_after_two_hundred_pages() {
    let replies: Vec<Reply> = (0..MAX_GRAPH_API_PAGES)
        .map(|index| {
            page(&format!(
                r#"{{"value":[{{"principalType":"Group","principalId":"g{index}"}}],"@odata.nextLink":"{{base}}/next"}}"#
            ))
        })
        .collect();
    let server = peer(replies).await;
    let transport = transport();
    let token = SecretString::from(String::from("token-1"));
    let (group_ids, teams) = read_assignments(&transport, &server.base, "sp-1", Some(&token))
        .await
        .unwrap();
    assert_eq!(group_ids.len(), MAX_GRAPH_API_PAGES);
    assert_eq!(teams.len(), MAX_GRAPH_API_PAGES);
    assert_eq!(
        server.handle.seen.lock().unwrap().len(),
        MAX_GRAPH_API_PAGES
    );
}

#[tokio::test]
async fn a_non_json_answer_is_an_empty_membership() {
    let server = peer(vec![failure(502, "upstream unavailable")]).await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: None,
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert!(groups.is_empty());
}

#[tokio::test]
async fn a_non_200_json_page_is_read_as_answered() {
    let server = peer(vec![failure(500, r#"{"value":[{"id":"g1"}]}"#)]).await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: None,
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1"]);
}

#[tokio::test]
async fn a_next_link_on_another_origin_receives_no_request() {
    let other = peer(Vec::new()).await;
    let server = peer(vec![page(&format!(
        r#"{{"value":[{{"id":"g1"}}],"@odata.nextLink":"{}/stolen"}}"#,
        other.base
    ))])
    .await;
    let token = SecretString::from(String::from("token-1"));
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: None,
        defaults: None,
        service: &service,
        token: Some(&token),
    })
    .await;
    assert!(groups.is_empty());
    assert_eq!(server.handle.seen.lock().unwrap().len(), 1);
    assert!(other.handle.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_assignment_next_link_on_another_origin_receives_no_request() {
    let other = peer(Vec::new()).await;
    let server = peer(vec![page(&format!(
        r#"{{"value":[{{"principalType":"Group","principalId":"g1"}}],"@odata.nextLink":"{}/stolen"}}"#,
        other.base
    ))])
    .await;
    let token = SecretString::from(String::from("token-1"));
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: Some(&token),
    })
    .await;
    assert!(groups.is_empty());
    let seen = server.handle.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer token-1"));
    assert_eq!(seen[0].content_type.as_deref(), Some("application/json"));
    assert!(other.handle.seen.lock().unwrap().is_empty());
    assert!(service.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn group_assignments_filter_the_membership_and_create_their_teams() {
    let server = peer(vec![
        page(
            r#"{"value":[{"principalType":"User","principalId":"user-1"},{"principalType":"Group","principalId":"g1","principalDisplayName":"Group One"}]}"#,
        ),
        page(r#"{"value":[{"id":"g1"},{"id":"g2"}]}"#),
    ])
    .await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1"]);
    let created = service.created.lock().unwrap().clone();
    assert_eq!(
        created,
        vec![CreatedTeam {
            team_id: String::from("g1"),
            team_alias: Some(String::from("Group One")),
            key_alias: Some(String::from("litellm.MicrosoftSSOHandler")),
        }]
    );
    let seen = server.handle.seen.lock().unwrap().clone();
    assert_eq!(seen[0].target, "/servicePrincipals/sp-1/appRoleAssignedTo");
    assert_eq!(seen[0].content_type.as_deref(), Some("application/json"));
    assert_eq!(seen[1].target, "/me/memberOf");
    assert_eq!(seen[1].content_type, None);
}

#[tokio::test]
async fn an_empty_assignment_list_leaves_every_membership() {
    let server = peer(vec![
        page(r#"{"value":[]}"#),
        page(r#"{"value":[{"id":"g1"},{"id":"g2"}]}"#),
    ])
    .await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1", "g2"]);
    assert!(service.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_null_group_assignment_still_filters_the_membership() {
    let server = peer(vec![
        page(r#"{"value":[{"principalType":"Group","principalId":null,"principalDisplayName":"Broken"}]}"#),
        page(r#"{"value":[{"id":"g1"}]}"#),
    ])
    .await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert!(groups.is_empty());
    assert!(service.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_empty_principal_id_skips_the_team_and_still_filters() {
    let server = peer(vec![
        page(r#"{"value":[{"principalType":"Group","principalId":"","principalDisplayName":"Empty"}]}"#),
        page(r#"{"value":[{"id":"g1"}]}"#),
    ])
    .await;
    let service = teams_with_database();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert!(groups.is_empty());
    assert!(service.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_missing_database_answers_empty_before_the_membership_pages() {
    let server = peer(vec![page(
        r#"{"value":[{"principalType":"Group","principalId":"g1"}]}"#,
    )])
    .await;
    let service = FakeTeams::default();
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert!(groups.is_empty());
    assert_eq!(server.handle.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_existing_team_is_left_untouched() {
    let server = peer(vec![
        page(
            r#"{"value":[{"principalType":"Group","principalId":"g1","principalDisplayName":"Group One"}]}"#,
        ),
        page(r#"{"value":[{"id":"g1"}]}"#),
    ])
    .await;
    let mut service = teams_with_database();
    service.existing.insert(String::from("g1"));
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1"]);
    assert!(service.created.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_lookup_is_logged_and_the_next_team_is_created() {
    let server = peer(vec![
        page(
            r#"{"value":[{"principalType":"Group","principalId":"g1"},{"principalType":"Group","principalId":"g2"}]}"#,
        ),
        page(r#"{"value":[{"id":"g1"},{"id":"g2"}]}"#),
    ])
    .await;
    let mut service = teams_with_database();
    service.failed_lookup = Some(String::from("g1"));
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1", "g2"]);
    let created = service.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].team_id, "g2");
}

#[tokio::test]
async fn a_failed_create_is_logged_and_the_next_team_is_created() {
    let server = peer(vec![
        page(
            r#"{"value":[{"principalType":"Group","principalId":"g1"},{"principalType":"Group","principalId":"g2"}]}"#,
        ),
        page(r#"{"value":[{"id":"g1"},{"id":"g2"}]}"#),
    ])
    .await;
    let mut service = teams_with_database();
    service.failed_create = Some(String::from("g1"));
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1", "g2"]);
    let created = service.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].team_id, "g2");
}

#[tokio::test]
async fn defaults_reach_the_created_team() {
    let server = peer(vec![
        page(
            r#"{"value":[{"principalType":"Group","principalId":"g1","principalDisplayName":"Group One"}]}"#,
        ),
        page(r#"{"value":[{"id":"g1"}]}"#),
    ])
    .await;
    let service = teams_with_database();
    let defaults = object(r#"{"models":["gpt-4o"],"budget_duration":"30d"}"#);
    let groups = run_membership(Run {
        base: &server.base,
        service_principal_id: Some("sp-1"),
        defaults: Some(TeamDefaults::Dictionary(&defaults)),
        service: &service,
        token: None,
    })
    .await;
    assert_eq!(groups, vec!["g1"]);
    assert_eq!(service.created.lock().unwrap().len(), 1);
    let requested = service.requested.lock().unwrap().clone();
    let JsonData::Object(fields) = &requested[0] else {
        panic!("a team request document");
    };
    assert_eq!(fields.get("models"), Some(&json(r#"["gpt-4o"]"#)));
    assert_eq!(
        fields.get("budget_duration"),
        Some(&JsonData::String(String::from("30d")))
    );
    assert_eq!(
        fields.get("team_alias"),
        Some(&JsonData::String(String::from("Group One")))
    );
}

#[rstest]
fn replays_the_microsoft_graph_corpus(#[files("fuzz/corpus/microsoft_graph/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("every corpus seed is readable");
    let Some((tag, body)) = bytes.split_first() else {
        return;
    };
    match tag {
        b'0' => drop(decode_microsoft_graph_page(body)),
        b'1' => drop(decode_service_principal_page(body)),
        _ => {}
    }
}

#[test]
fn the_graph_constants_match_the_source() {
    assert_eq!(MAX_GRAPH_API_PAGES, 200);
    assert_eq!(super::GRAPH_API_RESPONSE_KEY, "graph_api_user_groups");
}
