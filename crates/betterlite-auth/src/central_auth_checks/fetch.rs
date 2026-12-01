use std::fmt;
use std::future::Future;

use async_trait::async_trait;
use betterlite_db::database_availability::policy::AllowRequestsOnOutage;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_error::proxy_exception::ProxyException;
use futures_util::future::join5;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;

use crate::auth_policy_support::fetch::{FetchFailure, safe_fetch};
use crate::auth_policy_support::team::{
    TeamFromTokenError, team_obj_from_token, token_can_vouch_for_team,
};
use crate::auth_prefetch::rows::CachedProject;
use crate::auth_team_lookup::error::TeamLookupError;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::error::CentralChecksError;
use super::input::{EndUserFetch, UserFetch};

// What a per-entity fetch answer carries: the raw exception _safe_fetch re-raises, or a swallowed lookup failure.
#[derive(Clone, Debug)]
pub enum SlotFailure {
    // ProxyException or BudgetExceededError: raised before any fallback, in positional order
    Raised(Box<ProxyException>),
    // HTTPException outside the team slot: fallback material, so the slot reads as a missing row
    Http(Box<ProxyException>),
    // every other lookup failure is logged at debug and reads as a missing row
    Swallowed(String),
}

impl fmt::Display for SlotFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Raised(exception) | Self::Http(exception) => {
                formatter.write_str(exception.message.as_str())
            }
            Self::Swallowed(reason) => formatter.write_str(reason),
        }
    }
}

impl FetchFailure for SlotFailure {
    fn is_auth_failure(&self) -> bool {
        !matches!(self, Self::Swallowed(_))
    }
}

// The team slot keeps the lookup's own error, because _token_can_vouch_for_team reads its variant.
#[derive(Clone, Debug)]
pub enum TeamSlotFailure {
    Lookup(Box<TeamLookupError>),
    Raised(Box<ProxyException>),
}

impl fmt::Display for TeamSlotFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lookup(error) => write!(formatter, "{error}"),
            Self::Raised(exception) => formatter.write_str(exception.message.as_str()),
        }
    }
}

// http() is the only vouchable failure: every other lookup error is swallowed by _safe_fetch
impl FetchFailure for TeamSlotFailure {
    fn is_auth_failure(&self) -> bool {
        match self {
            Self::Lookup(error) => error.http().is_some(),
            Self::Raised(_) => true,
        }
    }
}

// The lookups the five positional fetches perform; the composition installs the real ones.
#[async_trait]
pub trait CentralFetches: Send + Sync {
    async fn team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure>;

    async fn user(&self, request: UserFetch<'_>) -> Result<Option<LiteLLMUserTable>, SlotFailure>;

    async fn project(&self, project_id: &str) -> Result<Option<CachedProject>, SlotFailure>;

    async fn end_user(
        &self,
        request: EndUserFetch<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, SlotFailure>;

    async fn global_spend(&self, token: &str) -> Result<Option<Decimal>, SlotFailure>;
}

#[derive(Debug, Default)]
pub struct Fetched {
    pub team: Option<LiteLLMTeamTableCachedObj>,
    pub user: Option<LiteLLMUserTable>,
    pub project: Option<CachedProject>,
    pub end_user: Option<LiteLLMEndUserTable>,
    pub global_spend: Option<Decimal>,
}

// asyncio.gather(*fetch_coros, return_exceptions=True), then the positional exception handling that follows it
pub async fn gather(
    fetches: &dyn CentralFetches,
    token: &UserAPIKeyAuth,
    end_user_id: Option<&str>,
    outage: &AllowRequestsOnOutage,
) -> Result<Fetched, CentralChecksError> {
    let key_end_user_budget_id = super::input::token_key_end_user_budget_id(token);
    let (team_result, user_result, project_result, end_user_result, global_spend_result) = join5(
        team_slot(fetches, token),
        user_slot(fetches, token),
        project_slot(fetches, token),
        end_user_slot(
            fetches,
            token,
            end_user_id,
            key_end_user_budget_id.as_deref(),
        ),
        global_spend_slot(fetches, token),
    )
    .await;
    raise_first(
        &team_result,
        &user_result,
        &project_result,
        &end_user_result,
        &global_spend_result,
    )?;
    Ok(Fetched {
        team: team_object(token, team_result, outage)?,
        user: user_result.unwrap_or_default(),
        project: project_result.unwrap_or_default(),
        end_user: end_user_result.unwrap_or_default(),
        global_spend: global_spend_result.unwrap_or_default(),
    })
}

// _safe_fetch over an optional row: a swallowed failure and a present-but-absent row both read as None
async fn slot<T, F>(label: &str, future: F) -> Result<Option<T>, SlotFailure>
where
    F: Future<Output = Result<Option<T>, SlotFailure>>,
{
    safe_fetch(label, future).await.map(Option::flatten)
}

async fn team_slot(
    fetches: &dyn CentralFetches,
    token: &UserAPIKeyAuth,
) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure> {
    match token.view.token.team_id.as_deref() {
        Some(id) if id != UI_TEAM_ID => safe_fetch("team", fetches.team(id))
            .await
            .map(Option::flatten),
        Some(_) | None => Ok(None),
    }
}

async fn user_slot(
    fetches: &dyn CentralFetches,
    token: &UserAPIKeyAuth,
) -> Result<Option<LiteLLMUserTable>, SlotFailure> {
    let Some(user_id) = token.view.token.user_id.as_deref() else {
        return Ok(None);
    };
    slot(
        "user",
        fetches.user(UserFetch {
            user_id,
            upsert: false,
        }),
    )
    .await
}

async fn project_slot(
    fetches: &dyn CentralFetches,
    token: &UserAPIKeyAuth,
) -> Result<Option<CachedProject>, SlotFailure> {
    let Some(project_id) = token.view.token.project_id.as_deref() else {
        return Ok(None);
    };
    slot("project", fetches.project(project_id)).await
}

// Python truthiness again: an empty end-user id fetches no end user
async fn end_user_slot(
    fetches: &dyn CentralFetches,
    token: &UserAPIKeyAuth,
    end_user_id: Option<&str>,
    key_end_user_budget_id: Option<&str>,
) -> Result<Option<LiteLLMEndUserTable>, SlotFailure> {
    let Some(end_user_id) = end_user_id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    slot(
        "end_user",
        fetches.end_user(EndUserFetch {
            end_user_id,
            token_end_user_max_budget: token.view.end_user_max_budget,
            key_end_user_budget_id,
        }),
    )
    .await
}

// get_global_proxy_spend(token=user_api_key_auth_obj.token or ""): a keyless token reads the empty key's spend
async fn global_spend_slot(
    fetches: &dyn CentralFetches,
    token: &UserAPIKeyAuth,
) -> Result<Option<Decimal>, SlotFailure> {
    let hashed = token
        .view
        .token
        .token
        .as_ref()
        .map_or_else(String::new, |secret| secret.expose_secret().to_owned());
    slot("global_spend", fetches.global_spend(&hashed)).await
}

// the gather loop: ProxyException and BudgetExceededError propagate in position order, team first
fn raise_first(
    team: &Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure>,
    user: &Result<Option<LiteLLMUserTable>, SlotFailure>,
    project: &Result<Option<CachedProject>, SlotFailure>,
    end_user: &Result<Option<LiteLLMEndUserTable>, SlotFailure>,
    global_spend: &Result<Option<Decimal>, SlotFailure>,
) -> Result<(), CentralChecksError> {
    if let Err(TeamSlotFailure::Raised(exception)) = team {
        return Err(CentralChecksError::Proxy(exception.clone()));
    }
    for failure in [user, project, end_user, global_spend] {
        if let Err(SlotFailure::Raised(exception)) = failure {
            return Err(CentralChecksError::Proxy(exception.clone()));
        }
    }
    Ok(())
}

// The team slot: the dashboard uses its token snapshot, and any other token team stands in only when it may vouch.
fn team_object(
    token: &UserAPIKeyAuth,
    result: Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure>,
    outage: &AllowRequestsOnOutage,
) -> Result<Option<LiteLLMTeamTableCachedObj>, CentralChecksError> {
    if token.view.token.team_id.as_deref() == Some(UI_TEAM_ID) {
        return team_obj_from_token(token).map(Some).map_err(from_token);
    }
    match result {
        Ok(row) => Ok(row),
        Err(TeamSlotFailure::Raised(exception)) => Err(CentralChecksError::Proxy(exception)),
        Err(TeamSlotFailure::Lookup(error)) => fallback_team(token, &error, outage),
    }
}

fn fallback_team(
    token: &UserAPIKeyAuth,
    error: &TeamLookupError,
    outage: &AllowRequestsOnOutage,
) -> Result<Option<LiteLLMTeamTableCachedObj>, CentralChecksError> {
    if token.view.token.team_id.is_none() {
        return Ok(None);
    }
    let vouched = token_can_vouch_for_team(token, error, outage)
        .map_err(|policy| CentralChecksError::other(policy.to_string()))?;
    if !vouched {
        return Err(lookup_failure(error));
    }
    team_obj_from_token(token).map(Some).map_err(from_token)
}

fn lookup_failure(error: &TeamLookupError) -> CentralChecksError {
    match error.http() {
        Some((status_code, _detail)) => CentralChecksError::http(error.to_string(), status_code),
        None => CentralChecksError::other(error.to_string()),
    }
}

fn from_token(error: TeamFromTokenError) -> CentralChecksError {
    CentralChecksError::other(error.to_string())
}
