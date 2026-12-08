use super::super::LiveAdmissionGates;
use crate::auth::central_auth_checks::rule::CentralAuthChecksRule;
use crate::mcp::live_admission::gate_rejection::GateRejection;
use crate::mcp::live_admission::{
    AdmissionGates as _, AdmissionRequest, GateFailure,
    testing::{key, request},
};
use crate::state::{
    auth_request_policy::Slot as PolicySlot, central_auth_checks::Slot as CommonSlot,
    request_body_safety::Slot as SafetySlot, virtual_key_routes::Slot as RouteSlot,
};
use async_trait::async_trait;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_cache::{AuthCacheError, payload::PayloadError};
use betterlite_auth::auth_org_lookup::{organization::OrgLookup, ports::OrgCache};
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::central_auth_checks::{
    error::CentralChecksError,
    fetch::{CentralFetches, SlotFailure, TeamSlotFailure},
    input::{
        CentralPolicyChecks, CheckSwitch, CommonChecksRequest, CounterBatch, EndUserFetch,
        EndUserIdResolution, PreAuthMetadata, ReservationRequest, SkipBudgetChecks, SkipRequest,
        TeamModelBudgetRequest, UserFetch,
    },
};
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::{
    auth_request_policy::Settings as PolicySettings,
    central_auth_checks::Settings as CommonSettings, request_body::Settings as BodySettings,
    request_body_safety::Settings as SafetySettings,
};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::{
    budget_permission_rows::LiteLLMBudgetTable,
    database_availability::policy::AllowRequestsOnOutage,
    identity_rows::{end_user::LiteLLMEndUserTable, user::LiteLLMUserTable},
    resource_rows::organization::OrganizationTable,
    team_rows::archived::LiteLLMTeamTableCachedObj,
};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method};
use rstest::rstest;
use rust_decimal::Decimal;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Checks {
    calls: Mutex<Vec<String>>,
}
#[async_trait]
impl CentralFetches for Checks {
    async fn team(&self, _id: &str) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure> {
        Ok(None)
    }
    async fn user(&self, request: UserFetch<'_>) -> Result<Option<LiteLLMUserTable>, SlotFailure> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("user:{}:{}", request.user_id, request.upsert));
        Ok(None)
    }
    async fn project(&self, _id: &str) -> Result<Option<CachedProject>, SlotFailure> {
        Ok(None)
    }
    async fn end_user(
        &self,
        _request: EndUserFetch<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, SlotFailure> {
        Ok(None)
    }
    async fn global_spend(&self, _token: &str) -> Result<Option<Decimal>, SlotFailure> {
        Ok(None)
    }
}
#[async_trait]
impl EndUserIdResolution for Checks {
    fn raw_id(&self, _body: &JsonObject, _headers: &HeaderMap) -> Option<String> {
        None
    }
    async fn resolve(
        &self,
        _raw: Option<&str>,
        _budget: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError> {
        Ok(None)
    }
}
type CacheWrite = Result<(), AuthCacheError>;

#[async_trait]
impl OrgCache for Checks {
    async fn read_org(
        &self,
        _key: &str,
        _local: bool,
    ) -> Result<Option<OrganizationTable>, AuthCacheError> {
        Ok(None)
    }
    async fn write_org(&self, _key: &str, _org: &OrganizationTable, _ttl: f64) -> CacheWrite {
        Ok(())
    }
    async fn read_project(&self, _key: &str) -> Result<Option<CachedProject>, AuthCacheError> {
        Ok(None)
    }
    async fn write_project(&self, _key: &str, _project: &CachedProject, _ttl: f64) -> CacheWrite {
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        60.0
    }
}
#[async_trait]
impl KeyDefaultBudgetSource for Checks {
    async fn key_default_budget(
        &self,
        _id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, PayloadError> {
        Ok(None)
    }
}
#[async_trait]
impl CentralPolicyChecks for Checks {
    async fn common_checks(
        &self,
        request: CommonChecksRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError> {
        assert_eq!(request.route, "/mcp");
        assert_eq!(request.method, Some("POST"));
        assert_eq!(request.body.get("probe"), Some(&Json::Bool(true)));
        assert_eq!(request.headers.get("x-probe").unwrap(), "present");
        self.calls.lock().unwrap().push("common".to_owned());
        if request.headers.contains_key("reject") {
            return Err(CentralChecksError::http("policy".to_owned(), 403));
        }
        Ok(request.token)
    }
    async fn team_model_budget(
        &self,
        _request: TeamModelBudgetRequest<'_>,
    ) -> Result<(), CentralChecksError> {
        self.calls.lock().unwrap().push("budget".to_owned());
        Ok(())
    }
    async fn reservation(
        &self,
        request: ReservationRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError> {
        self.calls.lock().unwrap().push("reservation".to_owned());
        Ok(request.token)
    }
}
impl PreAuthMetadata for Checks {
    fn pre_seed(&self, _body: &mut JsonObject, _route: &str) {}
    fn apply_header_tags(&self, _body: &mut JsonObject, _headers: &HeaderMap) {}
}
impl CounterBatch for Checks {
    fn bind(&self, _token: &UserAPIKeyAuth, _end_user: Option<&str>) {}
    fn release(&self) {
        self.calls.lock().unwrap().push("release".to_owned());
    }
}
impl SkipBudgetChecks for Checks {
    fn skip(&self, _request: &SkipRequest<'_>) -> Result<bool, CentralChecksError> {
        Ok(false)
    }
}
fn rule(checks: &Arc<Checks>) -> CentralAuthChecksRule {
    CentralAuthChecksRule {
        auth: key(r#"{"user_id":"stale"}"#).unwrap(),
        force_virtual_key_checks: CheckSwitch(true),
        custom_auth_configured: CheckSwitch(false),
        no_auth_dev_mode: CheckSwitch(false),
        additional_public_route: CheckSwitch(false),
        fetches: Arc::<Checks>::clone(checks),
        end_users: Arc::<Checks>::clone(checks),
        org: Arc::new(OrgLookup {
            store: None,
            cache: Arc::<Checks>::clone(checks),
            in_memory_ttl: 60.0,
        }),
        outage: AllowRequestsOnOutage::default(),
        default_budget: Arc::<Checks>::clone(checks),
        policy: Arc::<Checks>::clone(checks),
        metadata: Arc::<Checks>::clone(checks),
        counters: Arc::<Checks>::clone(checks),
        skip: Arc::<Checks>::clone(checks),
        applied: Mutex::new(None),
    }
}
struct Fixture {
    checks: Arc<Checks>,
    rule: CentralAuthChecksRule,
    policy: PolicySlot,
    routes: RouteSlot,
    common: CommonSlot,
    body_settings: BodySettings,
    limits: ApiLimits,
}
impl Default for Fixture {
    fn default() -> Self {
        let checks = Arc::new(Checks::default());
        let common_rule = rule(&checks);
        Self {
            checks,
            rule: common_rule,
            policy: PolicySlot {
                settings: Arc::new(PolicySettings::default()),
                body_safety: SafetySlot {
                    settings: Arc::new(SafetySettings::default()),
                },
            },
            routes: RouteSlot {
                team_allowed_routes: Vec::new(),
                registry: Arc::new(Mutex::new(PassThroughRegistry {
                    root_path: String::new(),
                    registrations: Vec::new(),
                })),
            },
            common: CommonSlot {
                settings: Arc::new(CommonSettings::default()),
            },
            body_settings: BodySettings::default(),
            limits: ApiLimits::default(),
        }
    }
}
impl Fixture {
    fn gates(&self) -> LiveAdmissionGates<'_> {
        LiveAdmissionGates {
            pre_db: &self.policy,
            routes: &self.routes,
            common: &self.common,
            common_rule: &self.rule,
            body_settings: &self.body_settings,
            limits: &self.limits,
            database: false,
        }
    }
}
pub(super) async fn pre_db_entry(
    slot: &PolicySlot,
    request: &AdmissionRequest,
    settings: &BodySettings,
    limits: &ApiLimits,
) -> Result<(), GateFailure<GateRejection>> {
    let fixture = Fixture::default();
    let gates = LiveAdmissionGates {
        pre_db: slot,
        body_settings: settings,
        limits,
        ..fixture.gates()
    };
    gates.pre_db_read_checks(request).await
}

#[rstest]
#[case::success(false)]
#[case::failure(true)]
#[tokio::test]
async fn production_gates(#[case] reject: bool) {
    let fixture = Fixture::default();
    let gates = fixture.gates();
    let checks = &fixture.checks;
    let common_rule = &fixture.rule;
    let mut input = request();
    input.body = Bytes::from_static(br#"{"probe":true}"#);
    input.method = Method::from_bytes(b"post").unwrap();
    input
        .headers
        .insert("x-probe", HeaderValue::from_static("present"));
    if reject {
        input
            .headers
            .insert("reject", HeaderValue::from_static("true"));
    }
    gates.pre_db_read_checks(&input).await.unwrap();
    let auth = key(r#"{"user_id":"live","allowed_routes":["/mcp"]}"#).unwrap();
    gates.route_allowed(&auth, &input).unwrap();
    let outcome = gates.common_checks(&auth, &input).await;
    if reject {
        assert!(matches!(
            outcome,
            Err(GateFailure::Rejected(GateRejection::Auth(_)))
        ));
        assert!(common_rule.applied.lock().unwrap().is_none());
    } else {
        outcome.unwrap();
        let applied = common_rule.applied.lock().unwrap();
        assert_eq!(
            key_identity(applied.as_ref().unwrap()).user_id,
            Some("live")
        );
    }
    let expected = if reject {
        vec!["user:live:false", "common", "release"]
    } else {
        vec![
            "user:live:false",
            "common",
            "budget",
            "reservation",
            "release",
        ]
    };
    assert_eq!(*checks.calls.lock().unwrap(), expected);
    input.route = "/forbidden".to_owned();
    assert!(matches!(
        gates.route_allowed(&auth, &input),
        Err(GateFailure::Rejected(_))
    ));
    input.body = Bytes::from_static(b"invalid");
    assert!(matches!(
        gates.common_checks(&auth, &input).await,
        Err(GateFailure::Rejected(GateRejection::Body(_)))
    ));
    assert_eq!(*checks.calls.lock().unwrap(), expected);
    let settings = PolicySettings {
        allowed_ips: None,
        use_x_forwarded_for: false,
        max_request_size_mb: None,
        max_response_size_mb: None,
        allowed_routes: Some(Vec::new()),
    };
    let forbidden = PolicySlot {
        settings: Arc::new(settings),
        body_safety: fixture.policy.body_safety.clone(),
    };
    let denied = LiveAdmissionGates {
        pre_db: &forbidden,
        ..gates
    };
    input.body = Bytes::from_static(b"{}");
    assert!(matches!(
        denied.pre_db_read_checks(&input).await,
        Err(GateFailure::Rejected(GateRejection::Auth(_)))
    ));
}
