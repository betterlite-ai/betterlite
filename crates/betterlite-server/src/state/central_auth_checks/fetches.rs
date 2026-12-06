use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_end_users::object::{EndUserObjects, EndUserRequest};
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::auth_model_budgets::global_spend::{
    GlobalSpendFetcher, get_global_proxy_spend,
};
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::project::get_project_object;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::central_auth_checks::fetch::{CentralFetches, SlotFailure, TeamSlotFailure};
use betterlite_auth::central_auth_checks::input::{EndUserFetch, UserFetch};
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use rust_decimal::Decimal;

type GatewayCache = AuthCache<DualCache<LocalMemoryOps>>;

// the five positional lookups, each a call into the module that already owns the read
pub(super) struct ProductionFetches {
    pub(super) team_lookup: Arc<TeamLookup>,
    pub(super) users: Option<Arc<UserLookup>>,
    pub(super) org: Arc<OrgLookup>,
    pub(super) end_users: EndUserRows,
    pub(super) global_spend: Option<GlobalSpendFetcher>,
    pub(super) max_budget: Decimal,
}

pub(super) struct EndUserRows {
    pub(super) rows: Option<Arc<DatabaseEndUsers>>,
    pub(super) cache: Arc<GatewayCache>,
    pub(super) registry: Arc<EndUserRegistry>,
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) max_end_user_budget_id: Option<String>,
}

// _safe_fetch's answer: a raised exception first, then the HTTPException, then the swallowed lookup text
pub(crate) fn failure(
    message: String,
    raised: Option<ProxyException>,
    http_status: Option<u16>,
) -> SlotFailure {
    if let Some(exception) = raised {
        return SlotFailure::Raised(Box::new(exception));
    }
    match http_status {
        Some(status) => SlotFailure::Http(Box::new(http_exception(message, status))),
        None => SlotFailure::Swallowed(message),
    }
}

// get_user_object(user_id_upsert=False): the lookup is by id alone, and the request's upsert switch rides along
const fn user_lookup(request: UserFetch<'_>) -> UserLookupRequest<'_> {
    UserLookupRequest {
        user_id: Some(request.user_id),
        sso_user_id: None,
        user_email: None,
        user_id_upsert: request.upsert,
        check_db_only: None,
    }
}

// _safe_fetch's swallowed lookup: an error without an HTTP status keeps its text and nothing else
fn swallowed<Answer, Failure>(answer: Result<Answer, Failure>) -> Result<Answer, SlotFailure>
where
    Failure: Display,
{
    match answer {
        Ok(value) => Ok(value),
        Err(error) => Err(failure(error.to_string(), None, None)),
    }
}

fn http_exception(message: String, status: u16) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: "auth_error".to_owned(),
        param: Some("None".to_owned()),
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// auth_checks.py reads the project with the request's clock
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}

#[async_trait]
impl CentralFetches for ProductionFetches {
    async fn team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure> {
        let request = TeamRequest {
            team_id,
            source: TeamSource::CacheThenDatabase,
            team_id_upsert: false,
        };
        match get_team_object(&self.team_lookup, request).await {
            Ok(team) => Ok(Some(team)),
            Err(error) => Err(TeamSlotFailure::Lookup(Box::new(error))),
        }
    }

    async fn user(&self, request: UserFetch<'_>) -> Result<Option<LiteLLMUserTable>, SlotFailure> {
        let Some(users) = self.users.as_deref() else {
            return Ok(None);
        };
        swallowed(users.get_user_object(user_lookup(request)).await)
    }

    async fn project(&self, project_id: &str) -> Result<Option<CachedProject>, SlotFailure> {
        get_project_object(&self.org, project_id, now())
            .await
            .map_err(|error| failure(error.to_string(), None, error.http()))
    }

    async fn end_user(
        &self,
        request: EndUserFetch<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, SlotFailure> {
        let lookup = EndUserRequest {
            end_user_id: Some(request.end_user_id),
            key_end_user_budget_id: request.key_end_user_budget_id,
            token_end_user_max_budget: request.token_end_user_max_budget,
        };
        let Some(rows) = self.end_users.rows.as_deref() else {
            return Ok(None);
        };
        let Some(store) = self.end_users.store.as_deref() else {
            return Ok(None);
        };
        let objects = EndUserObjects {
            rows: Some(rows),
            budgets: Some(rows),
            cache: self.end_users.cache.as_ref(),
            registry: &self.end_users.registry,
            store,
            max_end_user_budget_id: self.end_users.max_end_user_budget_id.as_deref(),
        };
        swallowed(objects.get_end_user_object(&lookup).await)
    }

    async fn global_spend(&self, token: &str) -> Result<Option<Decimal>, SlotFailure> {
        get_global_proxy_spend(
            self.max_budget,
            self.global_spend.as_ref(),
            LITELLM_PROXY_ADMIN_NAME,
            token,
        )
        .await
        .map_err(|error| failure(error.to_string(), None, None))
    }
}
