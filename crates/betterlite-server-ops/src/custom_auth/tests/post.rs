use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::EndUserRequest;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_validation::ports::{
    EndUserModelBudgetLimiter, KeyAccessEnforcer, KeyBudgetFallback, ProjectSnapshot,
    ProjectSource, RequestModels, ZeroCostProbe,
};
use betterlite_auth::auth_model_budgets::limits::UserModelBudgetLimiter;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::key_context::end_user::{EndUserSource, EnrichmentError};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{CHAT_ROUTE, now, record, seen, shared, wire};
use crate::custom_auth::post::{
    EndUserBudgetCheck, PostChecks, PostPorts, UserModelBudgetLookup, run_post_custom_checks,
};
use crate::custom_auth::token::PostToken;

fn exceeded_details(status_code: u16) -> BudgetExceededDetails {
    BudgetExceededDetails {
        current_cost: Decimal::new(5, 0),
        max_budget: Decimal::new(4, 0),
        message: Some("budget reached".to_owned()),
        provider: String::new(),
        entity_type: None,
        entity_id: None,
        status_code,
    }
}

fn budget_failure(status_code: u16) -> AuthFailure {
    AuthFailure::BudgetExceeded {
        message: "budget reached".to_owned(),
        status_code: Some(status_code),
        llm_provider: String::new(),
    }
}

fn principal(fields: &str) -> UserAPIKeyAuth {
    let parsed: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(parsed)).unwrap()
}

fn token_field(checked: &UserAPIKeyAuth, name: &str) -> JsonData {
    let encoded = serde_json::to_value(checked).unwrap();
    let JsonData::Object(fields) = serde_json::from_value(encoded).unwrap() else {
        panic!("a token serializes to an object");
    };
    fields.get(name).cloned().unwrap_or(JsonData::Null)
}

fn checks(run_common_checks: bool) -> PostChecks<'static> {
    PostChecks {
        run_common_checks,
        has_router: true,
        minimum_custom_key_length: 16,
        max_end_user_budget_id: None,
        now: now(),
    }
}

fn end_user_row() -> LiteLLMEndUserTable {
    serde_json::from_str(
        r#"{"user_id":"eu-1","blocked":false,"spend":2.0,"litellm_budget_table":{"max_budget":10.0}}"#,
    )
    .unwrap()
}

fn model_budget(entries: &[(&str, i64)]) -> BTreeMap<String, JsonData> {
    entries
        .iter()
        .map(|(name, limit)| {
            (
                (*name).to_owned(),
                JsonData::Number(serde_json::Number::from(*limit)),
            )
        })
        .collect()
}

struct Rig {
    log: super::SharedLog,
    end_users: ScriptedEndUsers,
    end_user_budget: ScriptedEndUserBudget,
    access: ScriptedAccess,
    models: ScriptedModels,
    zero: ScriptedZeroCost,
    key_budget: ScriptedKeyBudget,
    user_budget: ScriptedUserBudget,
    user_model: ScriptedUserModelBudget,
    end_user_model: ScriptedEndUserModelBudget,
    projects: ScriptedProjects,
}

impl Rig {
    fn new() -> Self {
        let log = shared();
        Self {
            end_users: ScriptedEndUsers {
                log: Arc::clone(&log),
                row: None,
                fault: None,
            },
            end_user_budget: ScriptedEndUserBudget {
                log: Arc::clone(&log),
                failure: None,
            },
            access: ScriptedAccess {
                log: Arc::clone(&log),
                failure: None,
            },
            models: ScriptedModels {
                log: Arc::clone(&log),
                replies: Mutex::new(VecDeque::new()),
            },
            zero: ScriptedZeroCost {
                log: Arc::clone(&log),
                zero: false,
            },
            key_budget: ScriptedKeyBudget {
                log: Arc::clone(&log),
                failure: None,
            },
            user_budget: ScriptedUserBudget {
                log: Arc::clone(&log),
                answer: None,
            },
            user_model: ScriptedUserModelBudget {
                log: Arc::clone(&log),
                failure: None,
            },
            end_user_model: ScriptedEndUserModelBudget {
                log: Arc::clone(&log),
                failure: None,
            },
            projects: ScriptedProjects {
                log: Arc::clone(&log),
                row: None,
            },
            log,
        }
    }

    fn ports(&self) -> PostPorts<'_> {
        PostPorts {
            end_users: &self.end_users,
            end_user_budget: &self.end_user_budget,
            access: &self.access,
            models: &self.models,
            zero_cost: &self.zero,
            key_budget: &self.key_budget,
            user_budget: &self.user_budget,
            user_model_budget: &self.user_model,
            end_user_model_budget: &self.end_user_model,
            projects: &self.projects,
        }
    }

    fn reply(&self, model: Option<&str>) {
        self.models
            .replies
            .lock()
            .unwrap()
            .push_back(model.map(|name| RequestedModels::One(name.to_owned())));
    }
}

enum LookupFault {
    Budget,
    Other,
}

struct ScriptedEndUsers {
    log: super::SharedLog,
    row: Option<LiteLLMEndUserTable>,
    fault: Option<LookupFault>,
}

#[async_trait]
impl EndUserSource for ScriptedEndUsers {
    async fn end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EnrichmentError> {
        record(
            &self.log,
            format!("end_user:{}", request.end_user_id.unwrap_or("none")),
        );
        match self.fault {
            Some(LookupFault::Budget) => Err(EnrichmentError::BudgetExceeded {
                details: Box::new(exceeded_details(422)),
            }),
            Some(LookupFault::Other) => Err(EnrichmentError::Other {
                message: "lookup failed".to_owned(),
            }),
            None => Ok(self.row.clone()),
        }
    }

    async fn default_budget(
        &self,
        _key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<LiteLLMBudgetTable>, EnrichmentError> {
        record(&self.log, "default_budget".to_owned());
        Ok(None)
    }
}

struct ScriptedEndUserBudget {
    log: super::SharedLog,
    failure: Option<AuthFailure>,
}

#[async_trait]
impl EndUserBudgetCheck for ScriptedEndUserBudget {
    async fn check(&self, end_user: &LiteLLMEndUserTable, route: &str) -> Result<(), AuthFailure> {
        record(
            &self.log,
            format!("end_user_budget:{}:{route}", end_user.user_id),
        );
        self.failure.clone().map_or(Ok(()), Err)
    }
}

struct ScriptedAccess {
    log: super::SharedLog,
    failure: Option<AuthFailure>,
}

#[async_trait]
impl KeyAccessEnforcer for ScriptedAccess {
    async fn enforce(
        &self,
        _token: &UserAPIKeyAuth,
        _request_data: &mut JsonObject,
        route: &str,
    ) -> Result<(), AuthFailure> {
        record(&self.log, format!("access:{route}"));
        self.failure.clone().map_or(Ok(()), Err)
    }
}

struct ScriptedModels {
    log: super::SharedLog,
    replies: Mutex<VecDeque<Option<RequestedModels>>>,
}

impl RequestModels for ScriptedModels {
    fn model(
        &self,
        _request_data: &JsonObject,
        _route: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<RequestedModels>, Box<AuthFailure>> {
        record(&self.log, "model".to_owned());
        Ok(self.replies.lock().unwrap().pop_front().flatten())
    }
}

struct ScriptedZeroCost {
    log: super::SharedLog,
    zero: bool,
}

impl ZeroCostProbe for ScriptedZeroCost {
    fn is_zero(&self, _model: &RequestedModels) -> bool {
        record(&self.log, "zero_cost".to_owned());
        self.zero
    }
}

struct ScriptedKeyBudget {
    log: super::SharedLog,
    failure: Option<AuthFailure>,
}

#[async_trait]
impl KeyBudgetFallback for ScriptedKeyBudget {
    async fn check(
        &self,
        _token: &UserAPIKeyAuth,
        model: &str,
        _request_data: &mut JsonObject,
        _route: &str,
    ) -> Result<(), AuthFailure> {
        record(&self.log, format!("key_budget:{model}"));
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        Ok(())
    }
}

struct ScriptedUserBudget {
    log: super::SharedLog,
    answer: Option<BTreeMap<String, JsonData>>,
}

#[async_trait]
impl UserModelBudgetLookup for ScriptedUserBudget {
    async fn read(&self, user_id: Option<&str>) -> Option<BTreeMap<String, JsonData>> {
        record(
            &self.log,
            format!("user_budget:{}", user_id.unwrap_or("none")),
        );
        self.answer.clone()
    }
}

struct ScriptedUserModelBudget {
    log: super::SharedLog,
    failure: Option<ErrorClass>,
}

#[async_trait]
impl UserModelBudgetLimiter for ScriptedUserModelBudget {
    async fn is_user_within_model_budget(
        &self,
        user_id: &str,
        _user_model_max_budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        record(&self.log, format!("user_model:{user_id}:{model}"));
        match &self.failure {
            Some(error) => Err(error.clone()),
            None => Ok(true),
        }
    }
}

struct ScriptedEndUserModelBudget {
    log: super::SharedLog,
    failure: Option<ErrorClass>,
}

#[async_trait]
impl EndUserModelBudgetLimiter for ScriptedEndUserModelBudget {
    async fn is_end_user_within_model_budget(
        &self,
        end_user_id: &str,
        budget_map: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        record(&self.log, format!("end_user_model:{end_user_id}:{model}"));
        let Some(_limit) = budget_map.get(model) else {
            return Ok(false);
        };
        self.failure.clone().map_or(Ok(true), Err)
    }
}

struct ScriptedProjects {
    log: super::SharedLog,
    row: Option<(Option<Payload>, Option<String>)>,
}

#[async_trait]
impl ProjectSource for ScriptedProjects {
    async fn get(&self, project_id: &str) -> Result<Option<ProjectSnapshot>, AuthFailure> {
        record(&self.log, format!("project:{project_id}"));
        Ok(self
            .row
            .clone()
            .map(|(metadata, alias)| ProjectSnapshot { metadata, alias }))
    }
}

#[rstest]
#[case::no_post_no_common(false, false)]
#[case::no_post_common(false, true)]
#[case::post_no_common(true, false)]
#[case::post_common(true, true)]
#[tokio::test]
async fn post_and_common_flags_four_combinations(
    #[case] post_enabled: bool,
    #[case] run_common_checks: bool,
) {
    let rig = Rig::new();
    let mut data = JsonObject::new();
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    let outcome = if post_enabled {
        run_post_custom_checks(
            token,
            &mut data,
            CHAT_ROUTE,
            &checks(run_common_checks),
            &rig.ports(),
        )
        .await
    } else {
        Ok(token)
    };
    outcome.unwrap();
    let logs = seen(&rig.log);
    let access_called = logs.iter().any(|entry| entry.starts_with("access:"));
    assert_eq!(
        access_called,
        post_enabled && run_common_checks,
        "post={post_enabled} common={run_common_checks} logs={logs:?}"
    );
    let post_called = logs.iter().any(|entry| entry.starts_with("user_budget:"));
    assert_eq!(post_called, post_enabled);
}

#[tokio::test]
async fn end_user_hard_before_expiry_even_zero_cost() {
    let mut rig = Rig::new();
    rig.end_users.row = Some(end_user_row());
    rig.end_user_budget.failure = Some(budget_failure(422));
    rig.zero.zero = true;
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","expires":"2020-01-01T00:00:00+00:00"}"#,
    );
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");
    assert_eq!(
        seen(&rig.log),
        vec![
            "end_user:eu-1".to_owned(),
            "end_user_budget:eu-1:/v1/chat/completions".to_owned()
        ]
    );

    let mut budget_lookup = Rig::new();
    budget_lookup.end_users.fault = Some(LookupFault::Budget);
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1"}"#);
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &budget_lookup.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");

    let mut other_lookup = Rig::new();
    other_lookup.end_users.fault = Some(LookupFault::Other);
    other_lookup.reply(Some("gpt-4"));
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1"}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &other_lookup.ports(),
    )
    .await
    .unwrap();
    assert!(
        seen(&other_lookup.log)
            .iter()
            .any(|entry| entry == "user_budget:none")
    );
}

#[tokio::test]
async fn common_flag_controls_access_only() {
    let common = Rig::new();
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(true),
        &common.ports(),
    )
    .await
    .unwrap();
    assert!(
        seen(&common.log)
            .iter()
            .any(|entry| entry == "access:/v1/chat/completions")
    );

    let mut without = Rig::new();
    without.access.failure = Some(AuthFailure::Http {
        detail: "model not allowed".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    });
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &without.ports(),
    )
    .await
    .unwrap();
    assert!(
        !seen(&without.log)
            .iter()
            .any(|entry| entry.starts_with("access:"))
    );

    let mut failing = Rig::new();
    failing.access.failure = Some(AuthFailure::Http {
        detail: "model not allowed".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    });
    let token = principal(r#"{"api_key":"sk-test-key-1234567890","user_id":"u1"}"#);
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(true),
        &failing.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.code, "403");
    assert_eq!(exception.message, "model not allowed");
}

#[tokio::test]
async fn key_model_budget_without_database() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "key_budget:gpt-4"),
        "{logs:?}"
    );

    // construct hashes an api_key into the token field, so only a token with neither stays null
    let without_token = Rig::new();
    without_token.reply(Some("gpt-4"));
    let token = principal(r#"{"user_id":"u1","model_max_budget":{"gpt-4":5.0}}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &without_token.ports(),
    )
    .await
    .unwrap();
    assert!(
        !seen(&without_token.log)
            .iter()
            .any(|entry| entry.starts_with("key_budget:"))
    );
}

#[tokio::test]
async fn fallback_recomputed_for_later_checks() {
    let mut rig = Rig::new();
    rig.reply(Some("cheap"));
    rig.reply(Some("expensive"));
    rig.user_budget.answer = Some(model_budget(&[("expensive", 3)]));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","model_max_budget":{"cheap":5.0}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "model".to_owned(),
            "zero_cost".to_owned(),
            "key_budget:cheap".to_owned(),
            "model".to_owned(),
            "user_budget:u1".to_owned(),
            "user_model:u1:expensive".to_owned(),
        ]
    );
}

#[tokio::test]
async fn free_model_still_attaches_user_budget() {
    let mut rig = Rig::new();
    rig.zero.zero = true;
    rig.reply(Some("free-model"));
    rig.user_budget.answer = Some(model_budget(&[("free-model", 2)]));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","user_model_max_budget":{"free-model":1}}"#,
    );
    let checked = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "user_budget:u1"),
        "{logs:?}"
    );
    assert!(!logs.iter().any(|entry| entry.starts_with("user_model:")));
    assert!(logs.iter().any(|entry| entry == "zero_cost"), "{logs:?}");
    let attached = token_field(&checked, "user_model_max_budget");
    let JsonData::Object(budget) = attached else {
        panic!("the looked-up user budget is attached");
    };
    assert_eq!(budget.len(), 1);
    assert_eq!(
        serde_json::to_string(budget.get("free-model").unwrap()).unwrap(),
        "2"
    );
}

#[tokio::test]
async fn failed_user_lookup_overwrites_custom_budget_null() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","user_model_max_budget":{"gpt-4":5}}"#,
    );
    let checked = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert!(seen(&rig.log).iter().any(|entry| entry == "user_budget:u1"));
    assert_eq!(
        token_field(&checked, "user_model_max_budget"),
        JsonData::Null
    );
}

#[tokio::test]
async fn user_then_end_user_model_checks() {
    let mut rig = Rig::new();
    rig.reply(Some("gpt-4"));
    rig.user_budget.answer = Some(model_budget(&[("gpt-4", 2)]));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","end_user_id":"eu-1","token":"sk-token-value","end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "end_user:eu-1".to_owned(),
            "model".to_owned(),
            "zero_cost".to_owned(),
            "user_budget:u1".to_owned(),
            "user_model:u1:gpt-4".to_owned(),
            "end_user_model:eu-1:gpt-4".to_owned(),
        ]
    );

    let mut failing = Rig::new();
    failing.reply(Some("gpt-4"));
    failing.end_user_model.failure =
        Some(ErrorClass::BudgetExceeded(Box::new(exceeded_details(422))));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","end_user_id":"eu-1","token":"sk-token-value","end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &failing.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.code, "422");
}

#[tokio::test]
async fn project_metadata_refresh_missing_row_unchanged() {
    let rig = Rig::new();
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","project_id":"p1","project_metadata":{"who":"keep"},"project_alias":"old"}"#,
    );
    let checked = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert!(seen(&rig.log).iter().any(|entry| entry == "project:p1"));
    let rebuilt = PostToken::new(&checked).unwrap();
    let kept = rebuilt.view.project_metadata.as_ref().unwrap();
    assert_eq!(
        kept.0.get("who"),
        Some(&JsonData::String("keep".to_owned()))
    );
    assert_eq!(rebuilt.view.project_alias.as_deref(), Some("old"));

    let mut found = Rig::new();
    found.projects.row = Some((
        Some(Payload(BTreeMap::from([(
            "team".to_owned(),
            JsonData::String("t1".to_owned()),
        )]))),
        Some("new".to_owned()),
    ));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","project_id":"p1","project_metadata":{"who":"keep"},"project_alias":"old"}"#,
    );
    let checked = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &found.ports(),
    )
    .await
    .unwrap();
    let rebuilt = PostToken::new(&checked).unwrap();
    let replaced = rebuilt.view.project_metadata.as_ref().unwrap();
    assert_eq!(
        replaced.0.get("team"),
        Some(&JsonData::String("t1".to_owned()))
    );
    assert_eq!(rebuilt.view.project_alias.as_deref(), Some("new"));
}

#[tokio::test]
async fn no_common_gate_or_reservation_here() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "model".to_owned(),
            "zero_cost".to_owned(),
            "key_budget:gpt-4".to_owned(),
            "model".to_owned(),
            "user_budget:u1".to_owned(),
        ]
    );
}

#[tokio::test]
async fn expired_token_rejected_with_hashed_key_param() {
    let rig = Rig::new();
    // construct replaces the token field with the api_key hash, so the abbreviation is the hash's tail
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","user_id":"u1","expires":"2020-01-01T00:00:00+00:00"}"#,
    );
    let failure = run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap_err();
    let exception = wire(&failure);
    assert_eq!(exception.error_type, "expired_key");
    assert_eq!(exception.code, "401");
    assert_eq!(exception.param.as_deref(), Some("sk-...7bc1"));
}

#[tokio::test]
async fn zero_cost_skips_both_model_budgets() {
    let mut rig = Rig::new();
    rig.zero.zero = true;
    rig.reply(Some("free-model"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","token":"sk-token-value","model_max_budget":{"gpt-4":5.0},"end_user_model_max_budget":{"gpt-4":3}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(logs.iter().any(|entry| entry == "zero_cost"), "{logs:?}");
    assert!(
        !logs.iter().any(|entry| entry.starts_with("key_budget:")),
        "{logs:?}"
    );
    assert!(
        !logs
            .iter()
            .any(|entry| entry.starts_with("end_user_model:")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn empty_end_user_budget_map_skips_end_user_model_check() {
    let rig = Rig::new();
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","end_user_model_max_budget":{}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "end_user:eu-1"),
        "{logs:?}"
    );
    assert!(
        !logs
            .iter()
            .any(|entry| entry.starts_with("end_user_model:")),
        "{logs:?}"
    );
}

#[tokio::test]
async fn empty_models_skip_key_budget() {
    let rig = Rig::new();
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(false),
        &rig.ports(),
    )
    .await
    .unwrap();
    // an empty model list must not enforce, and its recompute must not ask for the model again
    assert_eq!(
        seen(&rig.log),
        vec!["model".to_owned(), "user_budget:none".to_owned()]
    );
}

#[tokio::test]
async fn no_router_never_probes_zero_cost() {
    let mut rig = Rig::new();
    rig.zero.zero = true;
    rig.reply(Some("gpt-4"));
    let token = principal(
        r#"{"api_key":"sk-test-key-1234567890","token":"sk-token-value","model_max_budget":{"gpt-4":5.0}}"#,
    );
    let mut settings = checks(false);
    settings.has_router = false;
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &settings,
        &rig.ports(),
    )
    .await
    .unwrap();
    assert_eq!(
        seen(&rig.log),
        vec![
            "model".to_owned(),
            "key_budget:gpt-4".to_owned(),
            "model".to_owned(),
            "user_budget:none".to_owned(),
        ]
    );
}

#[tokio::test]
async fn common_checks_skip_immediate_end_user_budget() {
    let mut rig = Rig::new();
    rig.end_users.row = Some(end_user_row());
    rig.end_user_budget.failure = Some(budget_failure(422));
    let token =
        token(r#"{"api_key":"sk-test-key-1234567890","end_user_id":"eu-1","user_id":"u1"}"#);
    run_post_custom_checks(
        token,
        &mut JsonObject::new(),
        CHAT_ROUTE,
        &checks(true),
        &rig.ports(),
    )
    .await
    .unwrap();
    let logs = seen(&rig.log);
    assert!(
        logs.iter().any(|entry| entry == "end_user:eu-1"),
        "{logs:?}"
    );
    assert!(
        !logs
            .iter()
            .any(|entry| entry.starts_with("end_user_budget:")),
        "{logs:?}"
    );
}
