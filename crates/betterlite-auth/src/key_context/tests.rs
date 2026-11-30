#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::{LiteLLMEndUserTable, Region};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset, TimeDelta, TimeZone as _};
use rust_decimal::Decimal;
use secrecy::SecretString;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::auth_end_users::object::EndUserRequest;
use crate::auth_request_models::RequestedModels;
use crate::auth_request_models::catalog::CatalogError;
use crate::entity_model_access::error::EntityModelAccessError;
use crate::resolved_key::auth::{AuthInput, ParentOtelSpan, UserAPIKeyAuth};
use crate::user_roles::UserRole;

use super::assemble::{AssembleInput, assemble};
use super::end_user::{
    EndUserEnrichment, EndUserSource, EnrichmentError, lookup_end_user_and_budget,
};
use super::model_access::{
    FallbackRouteProbe, KeyModelAuthorizer, ModelAccess, ModelAccessError, ModelNameRules,
    ProbeDenial, RequestModelSource, enforce_model_access,
};
use super::service::{AuthServiceEvent, AuthServiceSink};
use super::targets::request_fallback_target_names;
use super::view::token_view;

fn parse(text: &str) -> BTreeMap<String, JsonData> {
    serde_json::from_str(text).expect("the fixture parses")
}

fn body(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the fixture parses")
}

fn key(text: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(parse(text))).expect("the fixture key constructs")
}

fn row(text: &str) -> LiteLLMUserTable {
    serde_json::from_str(text).expect("the user row parses")
}

fn at(seconds: i64) -> DateTime<FixedOffset> {
    let start = FixedOffset::east_opt(0)
        .expect("UTC is a valid offset")
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .single()
        .expect("the timestamp is valid");
    start
        .checked_add_signed(TimeDelta::seconds(seconds))
        .expect("the timestamp is valid")
}

struct Clock(DateTime<FixedOffset>);

impl SuccessClock for Clock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0
    }
}

#[derive(Default)]
struct Sink(Mutex<Vec<AuthServiceEvent>>);

impl Sink {
    fn events(&self) -> Vec<AuthServiceEvent> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl AuthServiceSink for Sink {
    fn emit(&self, event: &AuthServiceEvent) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.clone());
    }
}

fn assembled(explicit_role: Option<UserRole>, user: Option<&LiteLLMUserTable>) -> UserAPIKeyAuth {
    let api_key = SecretString::from("sk-live".to_owned());
    assemble(
        AssembleInput {
            user,
            api_key: &api_key,
            parent_otel_span: None,
            valid_token_dict: BTreeMap::new(),
            route: "/v1/chat/completions",
            start_time: at(0),
            explicit_role,
        },
        &Clock(at(0)),
        &Sink::default(),
    )
    .expect("the key assembles")
}

fn assemble_input<'request>(
    user: Option<&'request LiteLLMUserTable>,
    api_key: &'request SecretString,
    valid_token_dict: BTreeMap<String, JsonData>,
    parent_otel_span: Option<ParentOtelSpan>,
) -> AssembleInput<'request> {
    AssembleInput {
        user,
        api_key,
        parent_otel_span,
        valid_token_dict,
        route: "/v1/chat/completions",
        start_time: at(0),
        explicit_role: None,
    }
}

#[test]
fn success_hook_precedes_validation() {
    let sink = Sink::default();
    let api_key = SecretString::from("sk-live".to_owned());
    let result = assemble(
        assemble_input(None, &api_key, parse(r#"{"models":"not-a-list"}"#), None),
        &Clock(at(2)),
        &sink,
    );
    result.expect_err("a token dict with a non-list models field is rejected");
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].route, "/v1/chat/completions");
    assert_eq!(events[0].start_time, at(0));
    assert_eq!(events[0].end_time, at(2));
    assert_eq!(events[0].duration, TimeDelta::seconds(2));
}

#[test]
fn role_merge_order() {
    let customer = row(r#"{"user_id":"u1","user_role":"customer"}"#);
    assert_eq!(
        assembled(Some(UserRole::Team), Some(&customer))
            .extra
            .user_role,
        Some(UserRole::Team)
    );
    let stored = row(r#"{"user_id":"u1","user_role":"customer"}"#);
    assert_eq!(
        assembled(None, Some(&stored)).extra.user_role,
        Some(UserRole::Customer)
    );
    assert_eq!(
        assembled(None, None).extra.user_role,
        Some(UserRole::InternalUser)
    );
}

#[test]
fn user_fields_override_token_dict() {
    let user = row(
        r#"{"user_id":"u1","tpm_limit":5,"rpm_limit":6,"user_email":"user@example.com","spend":1.5,"max_budget":9,"model_max_budget":{"m":1}}"#,
    );
    let api_key = SecretString::from("sk-live".to_owned());
    let dict = parse(
        r#"{"user_tpm_limit":11,"user_email":"token@example.com","key_name":"k","user_model_max_budget":{"m":2}}"#,
    );
    let auth_key = assemble(
        assemble_input(Some(&user), &api_key, dict, None),
        &Clock(at(0)),
        &Sink::default(),
    )
    .expect("the key assembles");
    assert_eq!(auth_key.extra.user_tpm_limit, Some(5));
    assert_eq!(auth_key.extra.user_rpm_limit, Some(6));
    assert_eq!(
        auth_key.extra.user_email.as_deref(),
        Some("user@example.com")
    );
    assert_eq!(auth_key.extra.user_spend, Some(Decimal::new(15, 1)));
    assert_eq!(auth_key.extra.user_max_budget, Some(Decimal::new(9, 0)));
    assert_eq!(
        auth_key.extra.user_model_max_budget,
        Some(Payload(parse(r#"{"m":1}"#)))
    );
    assert_eq!(auth_key.view.token.key_name.as_deref(), Some("k"));
    let view = token_view(&auth_key);
    assert_eq!(view.user_spend.as_deref(), Some("1.5"));
    assert_eq!(view.user_max_budget.as_deref(), Some("9"));
}

#[test]
fn admin_user_final_override() {
    let admin = row(r#"{"user_id":"u1","user_role":"proxy_admin"}"#);
    assert_eq!(
        assembled(Some(UserRole::Customer), Some(&admin))
            .extra
            .user_role,
        Some(UserRole::ProxyAdmin)
    );
}

#[test]
fn request_context_no_cache_write() {
    let sink = Sink::default();
    let user = row(r#"{"user_id":"u1","user_email":"user@example.com"}"#);
    let api_key = SecretString::from("sk-live".to_owned());
    let auth_key = assemble(
        AssembleInput {
            user: Some(&user),
            api_key: &api_key,
            parent_otel_span: Some(ParentOtelSpan::Opaque),
            valid_token_dict: parse(r#"{"key_name":"k"}"#),
            route: "/v1/chat/completions",
            start_time: at(0),
            explicit_role: None,
        },
        &Clock(at(0)),
        &sink,
    )
    .expect("the key assembles");
    assert_eq!(auth_key.extra.request_route, None);
    assert!(!auth_key.extra.provenance.via_virtual_key);
    assert!(matches!(
        &auth_key.extra.parent_otel_span,
        Some(ParentOtelSpan::Opaque)
    ));
    assert_eq!(sink.events().len(), 1);

    // a token that names its own span keeps it over the caller's opaque marker
    let named = parse(r#"{"parent_otel_span":{"trace_id":"t1"}}"#);
    let explicit = assemble(
        assemble_input(None, &api_key, named, Some(ParentOtelSpan::Opaque)),
        &Clock(at(0)),
        &Sink::default(),
    )
    .expect("the key assembles");
    assert!(matches!(
        &explicit.extra.parent_otel_span,
        Some(ParentOtelSpan::Json(_))
    ));
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EndUserCall {
    end_user_id: Option<String>,
    key_budget_id: Option<String>,
    token_max: Option<Decimal>,
}

struct Source {
    requests: Mutex<Vec<EndUserCall>>,
    default_ids: Mutex<Vec<Option<String>>>,
    end_user: Mutex<Option<LiteLLMEndUserTable>>,
    end_user_error: Mutex<Option<EnrichmentError>>,
    budget: Mutex<Option<LiteLLMBudgetTable>>,
    budget_error: Mutex<Option<EnrichmentError>>,
}

fn new_source() -> Source {
    Source {
        requests: Mutex::new(Vec::new()),
        default_ids: Mutex::new(Vec::new()),
        end_user: Mutex::new(None),
        end_user_error: Mutex::new(None),
        budget: Mutex::new(None),
        budget_error: Mutex::new(None),
    }
}

fn take_error(slot: &Mutex<Option<EnrichmentError>>) -> Option<EnrichmentError> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

impl Source {
    fn requests(&self) -> Vec<EndUserCall> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn default_ids(&self) -> Vec<Option<String>> {
        self.default_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl EndUserSource for Source {
    async fn end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EnrichmentError> {
        let call = EndUserCall {
            end_user_id: request.end_user_id.map(str::to_owned),
            key_budget_id: request.key_end_user_budget_id.map(str::to_owned),
            token_max: request.token_end_user_max_budget,
        };
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
        if let Some(error) = take_error(&self.end_user_error) {
            return Err(error);
        }
        Ok(self
            .end_user
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn default_budget(
        &self,
        key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<LiteLLMBudgetTable>, EnrichmentError> {
        let recorded = key_end_user_budget_id.map(str::to_owned);
        self.default_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(recorded);
        if let Some(error) = take_error(&self.budget_error) {
            return Err(error);
        }
        Ok(self
            .budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}

fn end_user_row() -> LiteLLMEndUserTable {
    serde_json::from_str(
        r#"{"user_id":"eu-1","blocked":false,"allowed_model_region":"us","litellm_budget_table":{"tpm_limit":1,"rpm_limit":2,"tpd_limit":3,"max_budget":4,"model_max_budget":{"m":5}}}"#,
    )
    .expect("the end-user row parses")
}

fn budget_row() -> LiteLLMBudgetTable {
    serde_json::from_str(r#"{"tpm_limit":1,"max_budget":4}"#).expect("the budget row parses")
}

#[tokio::test]
async fn end_user_lookup_arguments() {
    let source = new_source();
    let mut token = key(
        r#"{"end_user_id":"eu-1","end_user_max_budget":7.5,"metadata":{"end_user_budget_id":"key-budget"}}"#,
    );
    let found = lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: &source,
        max_end_user_budget_id: Some("global"),
    })
    .await
    .expect("the lookup completes");
    assert!(found.is_none());
    assert_eq!(
        source.requests(),
        vec![EndUserCall {
            end_user_id: Some("eu-1".to_owned()),
            key_budget_id: Some("key-budget".to_owned()),
            token_max: Some(Decimal::new(75, 1)),
        }]
    );
    assert_eq!(source.default_ids(), vec![Some("key-budget".to_owned())]);
}

#[tokio::test]
async fn found_user_region_and_budget() {
    let end_user = end_user_row();
    let mut source = new_source();
    source.end_user = Mutex::new(Some(end_user.clone()));
    let mut token = key(r#"{"end_user_id":"eu-1"}"#);
    let found = lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: &source,
        max_end_user_budget_id: None,
    })
    .await
    .expect("the lookup completes");
    assert_eq!(found, Some(end_user));
    assert_eq!(token.view.end_user_id.as_deref(), Some("eu-1"));
    assert_eq!(token.view.end_user_tpm_limit, Some(1));
    assert_eq!(token.view.end_user_rpm_limit, Some(2));
    assert_eq!(token.view.end_user_tpd_limit, Some(3));
    assert_eq!(token.extra.allowed_model_region, Some(Region::Us));
    assert_eq!(
        token.view.end_user_model_max_budget,
        Some(Payload(parse(r#"{"m":5}"#)))
    );
    // update_valid_token_with_end_user_params never copies the budget's max_budget
    assert_eq!(token.view.end_user_max_budget, None);
}

#[tokio::test]
async fn missing_row_default_only() {
    let mut source = new_source();
    source.budget = Mutex::new(Some(budget_row()));
    let mut token = key(r#"{"end_user_id":"eu-1"}"#);
    let found = lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: &source,
        max_end_user_budget_id: Some("global"),
    })
    .await
    .expect("the lookup completes");
    assert!(found.is_none());
    assert_eq!(source.default_ids(), vec![None]);
    assert_eq!(token.view.end_user_id.as_deref(), Some("eu-1"));
    assert_eq!(token.view.end_user_tpm_limit, Some(1));
    assert_eq!(token.view.end_user_max_budget, Some(Decimal::new(4, 0)));
}

#[tokio::test]
async fn default_preserves_zero() {
    let mut source = new_source();
    source.budget = Mutex::new(Some(budget_row()));
    let mut token = key(r#"{"end_user_id":"eu-1","end_user_max_budget":0}"#);
    lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: &source,
        max_end_user_budget_id: Some("global"),
    })
    .await
    .expect("the lookup completes");
    assert_eq!(token.view.end_user_max_budget, Some(Decimal::ZERO));
    assert_eq!(token.view.end_user_tpm_limit, Some(1));
}

#[tokio::test]
async fn absent_id_passes_empty_to_budget() {
    let mut source = new_source();
    source.budget = Mutex::new(Some(budget_row()));
    let mut token = key("{}");
    let (logs, _guard) = Logs::capture();
    lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: &source,
        max_end_user_budget_id: Some("global"),
    })
    .await
    .expect("the lookup completes");
    assert!(
        logs.text().contains("end_user=Some(\"\")"),
        "{}",
        logs.text()
    );
    assert_eq!(token.view.end_user_tpm_limit, Some(1));
}

fn over_budget(status_code: u16) -> EnrichmentError {
    EnrichmentError::BudgetExceeded {
        details: Box::new(BudgetExceededDetails {
            current_cost: Decimal::new(5, 0),
            max_budget: Decimal::new(4, 0),
            message: Some("over budget".to_owned()),
            provider: String::new(),
            entity_type: Some("end_user".to_owned()),
            entity_id: Some("eu-1".to_owned()),
            status_code,
        }),
    }
}

#[tokio::test]
async fn budget_error_escapes() {
    let mut source = new_source();
    source.end_user_error = Mutex::new(Some(over_budget(429)));
    let mut token = key(r#"{"end_user_id":"eu-1","end_user_tpm_limit":7}"#);
    let error = lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: &source,
        max_end_user_budget_id: None,
    })
    .await
    .expect_err("the budget rejection escapes");
    assert_eq!(error.details.status_code, 429);
    assert_eq!(error.details.message.as_deref(), Some("over budget"));
    assert_eq!(token.view.end_user_tpm_limit, Some(7));
}

#[tokio::test]
async fn other_errors_debug_drop() {
    let mut source = new_source();
    source.end_user_error = Mutex::new(Some(EnrichmentError::Other {
        message: "db down".to_owned(),
    }));
    let mut token = key(r#"{"end_user_id":"eu-1"}"#);
    let (logs, _guard) = Logs::capture();
    let found = lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: &source,
        max_end_user_budget_id: None,
    })
    .await
    .expect("the error is swallowed");
    assert!(found.is_none());
    assert!(
        logs.text()
            .contains("Unable to find user in db. Error - db down"),
        "{}",
        logs.text()
    );
}

#[tokio::test]
async fn partial_enrichment_survives_error() {
    let mut source = new_source();
    source.budget_error = Mutex::new(Some(EnrichmentError::Other {
        message: "boom".to_owned(),
    }));
    let mut token = key(
        r#"{"end_user_id":"eu-1","end_user_tpm_limit":7,"end_user_max_budget":3,"allowed_model_region":"eu"}"#,
    );
    let found = lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: &source,
        max_end_user_budget_id: Some("global"),
    })
    .await
    .expect("the error is swallowed");
    assert!(found.is_none());
    assert_eq!(token.view.end_user_tpm_limit, Some(7));
    assert_eq!(token.view.end_user_max_budget, Some(Decimal::new(3, 0)));
    assert_eq!(token.extra.allowed_model_region, Some(Region::Eu));
}

#[derive(Default)]
struct Names {
    calls: Mutex<Vec<&'static str>>,
}

impl Names {
    fn calls(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ModelNameRules for Names {
    async fn normalize(&self, _request_data: &mut JsonObject) -> Result<(), CatalogError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("normalize");
        Ok(())
    }

    async fn resolve_alias(&self, _request_data: &mut JsonObject) -> Result<(), CatalogError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("alias");
        Ok(())
    }
}

struct Models {
    requested: RequestedModels,
    calls: Mutex<Vec<RequestedModels>>,
}

impl Models {
    fn named(requested: RequestedModels) -> Self {
        Self {
            requested,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<RequestedModels> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RequestModelSource for Models {
    fn model(&self, _request_data: &JsonObject) -> Result<RequestedModels, CatalogError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(self.requested.clone());
        Ok(self.requested.clone())
    }
}

#[derive(Default)]
struct Log {
    entries: Mutex<Vec<String>>,
}

impl Log {
    fn record(&self, entry: String) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    fn entries(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn denied(name: &str) -> EntityModelAccessError {
    EntityModelAccessError::Denied(Box::new(ModelAccessDeniedProxyException::new(
        format!("model {name} not allowed"),
        String::new(),
        "auth_error".to_owned(),
        Some("None".to_owned()),
        ExceptionCode::Status(403),
    )))
}

struct Authorizer {
    log: Arc<Log>,
    deny: Option<String>,
}

#[async_trait]
impl KeyModelAuthorizer for Authorizer {
    async fn authorize(
        &self,
        model: &RequestedModels,
        _token: &UserAPIKeyAuth,
    ) -> Result<(), EntityModelAccessError> {
        let name = match model {
            RequestedModels::None => String::new(),
            RequestedModels::One(name) => name.clone(),
            RequestedModels::Many(names) => names.join(","),
        };
        self.log.record(format!("authorize:{name}"));
        if self.deny.as_deref() == Some(name.as_str()) {
            return Err(denied(&name));
        }
        Ok(())
    }
}

fn route_failure() -> ProbeDenial {
    ProbeDenial(Box::new(ProxyException::new(ProxyExceptionInit {
        message: "no deployment".to_owned(),
        error_type: "auth_error".to_owned(),
        param: Some("None".to_owned()),
        code: ExceptionCode::Status(500),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

struct Probe {
    log: Arc<Log>,
    fail: Option<String>,
}

#[async_trait]
impl FallbackRouteProbe for Probe {
    async fn probe(&self, model: &str) -> Result<(), ProbeDenial> {
        self.log.record(format!("probe:{model}"));
        if self.fail.as_deref() == Some(model) {
            return Err(route_failure());
        }
        Ok(())
    }
}

#[derive(Default)]
struct Harness {
    log: Arc<Log>,
    names: Names,
    deny: Option<String>,
    fail_probe: Option<String>,
}

impl Harness {
    fn denying(mut self, name: &str) -> Self {
        self.deny = Some(name.to_owned());
        self
    }

    fn failing_probe(mut self, name: &str) -> Self {
        self.fail_probe = Some(name.to_owned());
        self
    }

    async fn run(
        &self,
        token: &UserAPIKeyAuth,
        request_data: &mut JsonObject,
        models: &Models,
    ) -> Result<(), ModelAccessError> {
        let authorizer = Authorizer {
            log: Arc::clone(&self.log),
            deny: self.deny.clone(),
        };
        let probe = Probe {
            log: Arc::clone(&self.log),
            fail: self.fail_probe.clone(),
        };
        enforce_model_access(ModelAccess {
            token,
            request_data,
            max_fallbacks: 5,
            names: &self.names,
            models,
            authorizer: &authorizer,
            probe: &probe,
        })
        .await
    }
}

#[tokio::test]
async fn normalize_then_alias_even_when_skipped() {
    let harness = Harness::default();
    let token = key(r#"{"config":{"model_list":[]}}"#);
    let mut request_data = body(r#"{"model":"m","fallbacks":["a"]}"#);
    let models = Models::named(RequestedModels::None);
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the skip succeeds");
    assert_eq!(harness.names.calls(), vec!["normalize", "alias"]);
    assert!(models.calls().is_empty());
    assert!(harness.log.entries().is_empty());
}

#[tokio::test]
async fn nonempty_config_skips_all_models() {
    let harness = Harness::default().denying("primary");
    let token = key(r#"{"config":{"model_list":[{"model_name":"x"}]}}"#);
    let mut request_data = body(r#"{"model":"primary","fallbacks":["a"]}"#);
    let models = Models::named(RequestedModels::One("primary".to_owned()));
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the config skips the checks");
    assert!(models.calls().is_empty());
    assert!(harness.log.entries().is_empty());
}

#[tokio::test]
async fn all_team_models_skips() {
    let harness = Harness::default().denying("primary");
    let token = key(r#"{"models":["gpt-4","all-team-models"]}"#);
    let mut request_data = body(r#"{"model":"primary","fallbacks":["a"]}"#);
    let models = Models::named(RequestedModels::One("primary".to_owned()));
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the team models skip the checks");
    assert!(models.calls().is_empty());
    assert!(harness.log.entries().is_empty());
}

#[tokio::test]
async fn primary_none_still_checks_fallbacks() {
    let harness = Harness::default();
    let token = key(r#"{"models":["gpt-4"]}"#);
    let mut request_data = body(r#"{"fallbacks":["a"]}"#);
    let models = Models::named(RequestedModels::None);
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the fallbacks pass");
    assert_eq!(
        harness.log.entries(),
        vec!["authorize:a".to_owned(), "probe:a".to_owned()]
    );
}

#[tokio::test]
async fn primary_denial_stops() {
    let harness = Harness::default().denying("primary");
    let token = key("{}");
    let mut request_data = body(r#"{"model":"primary","fallbacks":["a"]}"#);
    let models = Models::named(RequestedModels::One("primary".to_owned()));
    let error = harness
        .run(&token, &mut request_data, &models)
        .await
        .expect_err("the primary denial fails the request");
    assert!(matches!(error, ModelAccessError::Authorize(_)));
    assert_eq!(harness.log.entries(), vec!["authorize:primary".to_owned()]);
}

#[tokio::test]
async fn fallback_string_or_model_dict() {
    let harness = Harness::default();
    let token = key("{}");
    let mut request_data =
        body(r#"{"fallbacks":["s",{"model":"d"}],"context_window_fallbacks":["c"]}"#);
    let models = Models::named(RequestedModels::None);
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the fallbacks pass");
    assert_eq!(
        harness.log.entries(),
        vec![
            "authorize:s".to_owned(),
            "probe:s".to_owned(),
            "authorize:d".to_owned(),
            "probe:d".to_owned(),
            "authorize:c".to_owned(),
            "probe:c".to_owned(),
        ]
    );
}

#[tokio::test]
async fn fallback_nonstring_ignored() {
    let harness = Harness::default();
    let token = key("{}");
    let mut request_data = body(r#"{"fallbacks":[1,{"model":2},{"other":[]},{"model":"ok"}]}"#);
    let models = Models::named(RequestedModels::None);
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the fallbacks pass");
    assert_eq!(
        harness.log.entries(),
        vec!["authorize:ok".to_owned(), "probe:ok".to_owned()]
    );
}

#[tokio::test]
async fn fallback_empty_string_retained() {
    let harness = Harness::default();
    let token = key("{}");
    let mut request_data = body(r#"{"fallbacks":[""]}"#);
    let models = Models::named(RequestedModels::None);
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the fallbacks pass");
    assert_eq!(
        harness.log.entries(),
        vec!["authorize:".to_owned(), "probe:".to_owned()]
    );
}

#[tokio::test]
async fn fallback_dedup_order() {
    let harness = Harness::default();
    let token = key("{}");
    let mut request_data = body(r#"{"fallbacks":["b","a","b",{"model":"a"},"c"]}"#);
    let models = Models::named(RequestedModels::None);
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the fallbacks pass");
    assert_eq!(
        harness.log.entries(),
        vec![
            "authorize:b".to_owned(),
            "probe:b".to_owned(),
            "authorize:a".to_owned(),
            "probe:a".to_owned(),
            "authorize:c".to_owned(),
            "probe:c".to_owned(),
        ]
    );
}

#[tokio::test]
async fn fallback_authorize_before_probe() {
    let harness = Harness::default();
    let token = key("{}");
    let mut request_data = body(r#"{"fallbacks":["a","b"]}"#);
    let models = Models::named(RequestedModels::None);
    harness
        .run(&token, &mut request_data, &models)
        .await
        .expect("the fallbacks pass");
    assert_eq!(
        harness.log.entries(),
        vec![
            "authorize:a".to_owned(),
            "probe:a".to_owned(),
            "authorize:b".to_owned(),
            "probe:b".to_owned(),
        ]
    );
}

#[tokio::test]
async fn probe_failure_stops_later_targets() {
    let harness = Harness::default().failing_probe("a");
    let token = key("{}");
    let mut request_data = body(r#"{"fallbacks":["a","b"]}"#);
    let models = Models::named(RequestedModels::None);
    let error = harness
        .run(&token, &mut request_data, &models)
        .await
        .expect_err("the probe failure fails the request");
    assert!(matches!(error, ModelAccessError::Probe(_)));
    assert_eq!(
        harness.log.entries(),
        vec!["authorize:a".to_owned(), "probe:a".to_owned()]
    );
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn capture() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(logs.clone())
            .finish();
        (logs, set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .expect("the captured logs are UTF-8")
    }
}

impl io::Write for Logs {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Logs {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// the body falls back to a target buried that many mappings deep
fn nested_fallbacks(levels: usize) -> JsonObject {
    let mut nested = String::from(r#"{"x":[]}"#);
    for _ in 1..levels {
        nested = format!(r#"{{"x":[{nested}]}}"#);
    }
    body(&format!(r#"{{"fallbacks":[{nested}]}}"#))
}

#[test]
fn fallback_depth_boundary() {
    request_fallback_target_names(&nested_fallbacks(10), 5).expect("the cap allows ten levels");
    request_fallback_target_names(&nested_fallbacks(11), 5)
        .expect_err("the eleventh level passes the cap");
}
