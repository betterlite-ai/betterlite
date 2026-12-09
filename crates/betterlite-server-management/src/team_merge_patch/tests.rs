#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use super::effects::{TeamMergePatchCaller, TeamMergePatchEffects};
use super::error::TeamMergePatchError;
use super::patch_team;
use crate::team_request_contracts::update::{PatchTeamRequest, UpdateTeamRequest};
use crate::team_update::execute::TeamUpdateResponse;
use crate::team_update::steps::DB_NOT_CONNECTED_ERROR;

fn json(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the fixture is JSON")
}

fn patch(text: &str) -> PatchTeamRequest {
    PatchTeamRequest::from_value(&json(text)).expect("the fixture is a patch body")
}

fn principal() -> Principal {
    serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#,
    )
    .expect("the fixture is a principal")
}

fn team(alias: &str) -> LiteLLMTeamTable {
    let text = format!(r#"{{"team_id":"team-1","team_alias":"{alias}"}}"#);
    serde_json::from_str(&text).expect("the fixture is a team row")
}

fn response(team_id: &str, alias: &str) -> TeamUpdateResponse {
    TeamUpdateResponse {
        team_id: team_id.to_owned(),
        data: team(alias),
    }
}

struct Executed {
    request: UpdateTeamRequest,
    subject: String,
    changed_by: Option<String>,
}

#[derive(Default)]
struct FakeEffects {
    connected: bool,
    stored: Option<JsonData>,
    lookups: AtomicUsize,
    merge_inputs: Mutex<Vec<(JsonData, JsonData)>>,
    merge_result: Mutex<Option<Result<JsonData, TeamMergePatchError>>>,
    executed: Mutex<Option<Executed>>,
    execute_result: Mutex<Option<Result<TeamUpdateResponse, TeamMergePatchError>>>,
}

#[async_trait]
impl TeamMergePatchEffects for FakeEffects {
    fn database_connected(&self) -> bool {
        self.connected
    }

    async fn find_team_metadata(
        &self,
        _team_id: &str,
    ) -> Result<Option<JsonData>, TeamMergePatchError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Ok(self.stored.clone())
    }

    fn merge_metadata(
        &self,
        stored: &JsonData,
        patch: &JsonData,
    ) -> Result<JsonData, TeamMergePatchError> {
        self.merge_inputs
            .lock()
            .unwrap()
            .push((stored.clone(), patch.clone()));
        self.merge_result
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Ok(patch.clone()))
    }

    async fn execute(
        &self,
        request: &UpdateTeamRequest,
        caller: &TeamMergePatchCaller<'_>,
    ) -> Result<TeamUpdateResponse, TeamMergePatchError> {
        *self.executed.lock().unwrap() = Some(Executed {
            request: request.clone(),
            subject: caller.principal.subject.clone(),
            changed_by: caller.litellm_changed_by.map(str::to_owned),
        });
        let outcome = self.execute_result.lock().unwrap().take();
        match outcome {
            Some(result) => result,
            None => Ok(response("team-1", "Team One")),
        }
    }
}

fn http_error(error: TeamMergePatchError) -> (u16, String) {
    let TeamMergePatchError::Http { status, message } = error else {
        panic!("the adapter answers an HTTPException");
    };
    (status, message)
}

#[tokio::test]
async fn database_before_id_mismatch() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: false,
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_id":"team-other","team_alias":"Renamed"}"#);
    let (status, message) = http_error(
        patch_team("team-1", request, &caller, &fake)
            .await
            .unwrap_err(),
    );
    assert_eq!(status, 500);
    assert_eq!(message, DB_NOT_CONNECTED_ERROR);
    assert_eq!(fake.lookups.load(Ordering::SeqCst), 0);
    assert!(fake.executed.lock().unwrap().is_none());
}

#[tokio::test]
async fn body_id_mismatch() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_id":"team-other","team_alias":"Renamed"}"#);
    let (status, message) = http_error(
        patch_team("team-1", request, &caller, &fake)
            .await
            .unwrap_err(),
    );
    assert_eq!(status, 400);
    assert!(message.contains("team-other"));
    assert!(message.contains("team-1"));
    assert_eq!(fake.lookups.load(Ordering::SeqCst), 0);
    assert!(fake.executed.lock().unwrap().is_none());
}

#[tokio::test]
async fn body_id_matching_path() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_id":"team-1","team_alias":"Renamed"}"#);
    let table = patch_team("team-1", request, &caller, &fake).await.unwrap();
    assert_eq!(table.fields.base.team_alias.as_deref(), Some("Team One"));
    let recorded = fake.executed.lock().unwrap();
    let record = recorded.as_ref().expect("the executor ran");
    assert_eq!(record.request.team_id, "team-1");
    assert_eq!(record.request.fields.team_alias.as_deref(), Some("Renamed"));
}

#[tokio::test]
async fn metadata_team_missing() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        ..FakeEffects::default()
    };
    let request = patch(r#"{"metadata":{"cost_center":"1234"}}"#);
    let (status, message) = http_error(
        patch_team("team-1", request, &caller, &fake)
            .await
            .unwrap_err(),
    );
    assert_eq!(status, 404);
    assert_eq!(message, "Team not found, passed team_id=team-1");
    assert_eq!(fake.lookups.load(Ordering::SeqCst), 1);
    assert!(fake.executed.lock().unwrap().is_none());
}

#[tokio::test]
async fn metadata_absent() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_alias":"Renamed"}"#);
    let table = patch_team("team-1", request, &caller, &fake).await.unwrap();
    assert_eq!(table.fields.base.team_alias.as_deref(), Some("Team One"));
    assert_eq!(fake.lookups.load(Ordering::SeqCst), 0);
    let recorded = fake.executed.lock().unwrap();
    let record = recorded.as_ref().expect("the executor ran");
    assert_eq!(record.request.team_id, "team-1");
    assert!(record.request.fields.metadata.is_none());
}

#[tokio::test]
async fn metadata_recursive_null() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let stored = json(r#"{"keep":"v","nested":{"a":1,"b":2}}"#);
    let merged = json(r#"{"keep":"v","nested":{"b":2}}"#);
    let fake = FakeEffects {
        connected: true,
        stored: Some(stored.clone()),
        merge_result: Mutex::new(Some(Ok(merged.clone()))),
        ..FakeEffects::default()
    };
    let request = patch(r#"{"metadata":{"nested":{"a":null}}}"#);
    let _table = patch_team("team-1", request, &caller, &fake).await.unwrap();
    let inputs = fake.merge_inputs.lock().unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].0, stored);
    assert_eq!(inputs[0].1, json(r#"{"nested":{"a":null}}"#));
    let recorded = fake.executed.lock().unwrap();
    let record = recorded.as_ref().expect("the executor ran");
    let JsonData::Object(expected) = merged else {
        panic!("the fixture is an object");
    };
    assert_eq!(record.request.fields.metadata.as_ref(), Some(&expected));
}

#[tokio::test]
async fn metadata_replaces_non_object() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        stored: Some(json(r#"[1,2,3]"#)),
        ..FakeEffects::default()
    };
    let request = patch(r#"{"metadata":{"x":1}}"#);
    let _table = patch_team("team-1", request, &caller, &fake).await.unwrap();
    let inputs = fake.merge_inputs.lock().unwrap();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].0, json("{}"));
    assert_eq!(inputs[0].1, json(r#"{"x":1}"#));
    let recorded = fake.executed.lock().unwrap();
    let record = recorded.as_ref().expect("the executor ran");
    assert_eq!(
        record.request.fields.metadata.as_ref(),
        Some(&BTreeMap::from([("x".to_owned(), json("1"))]))
    );
}

#[tokio::test]
async fn merge_depth_error() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        stored: Some(json("{}")),
        merge_result: Mutex::new(Some(Err(TeamMergePatchError::failure(
            None,
            "JSON merge patch nesting exceeds the maximum depth of 64",
        )))),
        ..FakeEffects::default()
    };
    let request = patch(r#"{"metadata":{"a":{"b":1}}}"#);
    let error = patch_team("team-1", request, &caller, &fake)
        .await
        .unwrap_err();
    let TeamMergePatchError::Failure {
        status_code,
        message,
    } = error
    else {
        panic!("the depth error is a plain ValueError");
    };
    assert_eq!(status_code, None);
    assert_eq!(
        message,
        "JSON merge patch nesting exceeds the maximum depth of 64"
    );
    assert!(fake.executed.lock().unwrap().is_none());
}

#[tokio::test]
async fn executor_data_unwrapped() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        execute_result: Mutex::new(Some(Ok(response("wrapper-id", "Inner")))),
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_alias":"Renamed"}"#);
    let table = patch_team("team-1", request, &caller, &fake).await.unwrap();
    assert_eq!(table.fields.base.team_id, "team-1");
    assert_eq!(table.fields.base.team_alias.as_deref(), Some("Inner"));
}

#[tokio::test]
async fn changed_by_forwarded() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: Some("admin@example.com"),
    };
    let fake = FakeEffects {
        connected: true,
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_alias":"Renamed"}"#);
    let _table = patch_team("team-1", request, &caller, &fake).await.unwrap();
    let recorded = fake.executed.lock().unwrap();
    let record = recorded.as_ref().expect("the executor ran");
    assert_eq!(record.changed_by.as_deref(), Some("admin@example.com"));
    assert_eq!(record.subject, "caller");
}

#[tokio::test]
async fn executor_permission_denied() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        execute_result: Mutex::new(Some(Err(TeamMergePatchError::http(
            403,
            "You do not have access to this team",
        )))),
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_alias":"Renamed"}"#);
    let (status, message) = http_error(
        patch_team("team-1", request, &caller, &fake)
            .await
            .unwrap_err(),
    );
    assert_eq!(status, 403);
    assert_eq!(message, "You do not have access to this team");
    assert!(fake.executed.lock().unwrap().is_some());
}

#[tokio::test]
async fn executor_error_passthrough() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let exception = ProxyException::new(ProxyExceptionInit {
        message: "team budget exceeded".to_owned(),
        error_type: "team_budget_exceeded".to_owned(),
        param: Some("max_budget".to_owned()),
        code: ExceptionCode::Status(400),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let fake = FakeEffects {
        connected: true,
        execute_result: Mutex::new(Some(Err(TeamMergePatchError::Proxy(Box::new(
            exception.clone(),
        ))))),
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_alias":"Renamed"}"#);
    let error = patch_team("team-1", request, &caller, &fake)
        .await
        .unwrap_err();
    let TeamMergePatchError::Proxy(returned) = error else {
        panic!("a ProxyException passes through untouched");
    };
    assert_eq!(*returned, exception);
}

#[tokio::test]
async fn generic_carried_status_and_null_param() {
    let principal = principal();
    let caller = TeamMergePatchCaller {
        principal: &principal,
        litellm_changed_by: None,
    };
    let fake = FakeEffects {
        connected: true,
        execute_result: Mutex::new(Some(Err(TeamMergePatchError::failure(
            Some(418),
            "simulated upstream failure",
        )))),
        ..FakeEffects::default()
    };
    let request = patch(r#"{"team_alias":"Renamed"}"#);
    let error = patch_team("team-1", request, &caller, &fake)
        .await
        .unwrap_err();
    let TeamMergePatchError::Failure {
        status_code,
        message,
    } = error
    else {
        panic!("a generic exception stays a plain failure");
    };
    assert_eq!(status_code, Some(418));
    assert_eq!(message, "simulated upstream failure");
}
