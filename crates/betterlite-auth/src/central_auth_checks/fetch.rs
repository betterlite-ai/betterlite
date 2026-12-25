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

use crate::auth_end_users::defaults::key_end_user_budget_id;
use crate::auth_policy_support::fetch::{FetchFailure, safe_fetch};
use crate::auth_policy_support::team::{team_obj_from_token, token_can_vouch_for_team};
use crate::auth_prefetch::rows::CachedProject;
use crate::auth_team_lookup::error::TeamLookupError;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::error::CentralChecksError;
use super::input::{EndUserFetch, UserFetch};

// What a per-entity fetch answer carries: the raw exception _safe_fetch re-raises, or a swallowed lookup failure.
#[derive(Clone, Debug, thiserror::Error)]
pub enum SlotFailure {
    // ProxyException or BudgetExceededError: raised before any fallback, in positional order
    #[error("{0}")]
    Raised(Box<ProxyException>),
    // HTTPException outside the team slot: fallback material, so the slot reads as a missing row
    #[error("{0}")]
    Http(Box<ProxyException>),
    // every other lookup failure is logged at debug and reads as a missing row
    #[error("{0}")]
    Swallowed(String),
}

impl FetchFailure for SlotFailure {
    fn is_auth_failure(&self) -> bool {
        !matches!(self, Self::Swallowed(_))
    }
}

// The team slot keeps the lookup's own error, because _token_can_vouch_for_team reads its variant.
#[derive(Debug, thiserror::Error)]
pub enum TeamSlotFailure {
    #[error("{0}")]
    Lookup(Box<TeamLookupError>),
    #[error("{0}")]
    Raised(Box<ProxyException>),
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
    let slots = fetch_slots(fetches, token, end_user_id).await;
    raise_first(
        &slots.team,
        &slots.user,
        &slots.project,
        &slots.end_user,
        &slots.global_spend,
    )?;
    Ok(Fetched {
        team: team_object(token, slots.team, outage)?,
        user: slots.user.unwrap_or_default(),
        project: slots.project.unwrap_or_default(),
        end_user: slots.end_user.unwrap_or_default(),
        global_spend: slots.global_spend.unwrap_or_default(),
    })
}

// The five fetch results in their positional order, before the team fallback and the missing-row defaults.
struct Slots {
    team: Result<Option<LiteLLMTeamTableCachedObj>, TeamSlotFailure>,
    user: Result<Option<LiteLLMUserTable>, SlotFailure>,
    project: Result<Option<CachedProject>, SlotFailure>,
    end_user: Result<Option<LiteLLMEndUserTable>, SlotFailure>,
    global_spend: Result<Option<Decimal>, SlotFailure>,
}

// The five fetches run together; an absent id skips its fetch and reads as a missing row.
async fn fetch_slots(
    fetches: &dyn CentralFetches,
    token: &UserAPIKeyAuth,
    end_user_id: Option<&str>,
) -> Slots {
    let key = &token.view.token;
    let secret = key.token.as_ref();
    let hashed = secret.map_or_else(String::new, |value| value.expose_secret().to_owned());
    let key_budget_id = key_end_user_budget_id(Some(&key.metadata)).map(str::to_owned);
    let end_user = end_user_id.filter(|id| !id.is_empty());
    let team = key.team_id.as_deref().filter(|id| *id != UI_TEAM_ID);
    let user = key.user_id.as_deref();
    let project = key.project_id.as_deref();
    let user_fetch = user.map(|id| {
        fetches.user(UserFetch {
            user_id: id,
            upsert: false,
        })
    });
    let end_user_fetch = end_user.map(|id| {
        fetches.end_user(EndUserFetch {
            end_user_id: id,
            token_end_user_max_budget: token.view.end_user_max_budget,
            key_end_user_budget_id: key_budget_id.as_deref(),
        })
    });
    let (team_row, user_row, project_row, end_user_row, spend_row) = join5(
        optional_row("team", team.map(|id| fetches.team(id))),
        optional_row("user", user_fetch),
        optional_row("project", project.map(|id| fetches.project(id))),
        optional_row("end_user", end_user_fetch),
        optional_row("global_spend", Some(fetches.global_spend(&hashed))),
    )
    .await;
    Slots {
        team: team_row,
        user: user_row,
        project: project_row,
        end_user: end_user_row,
        global_spend: spend_row,
    }
}

// A slot fetches only when its id is present; safe_fetch already turns a swallowed lookup into a missing row.
async fn optional_row<T, E, Fut>(label: &str, future: Option<Fut>) -> Result<Option<T>, E>
where
    E: FetchFailure,
    Fut: Future<Output = Result<Option<T>, E>>,
{
    match future {
        Some(pending) => safe_fetch(label, pending).await.map(Option::flatten),
        None => Ok(None),
    }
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
    raise_raised(user)?;
    raise_raised(project)?;
    raise_raised(end_user)?;
    raise_raised(global_spend)
}

fn raise_raised<T>(result: &Result<Option<T>, SlotFailure>) -> Result<(), CentralChecksError> {
    if let Err(SlotFailure::Raised(exception)) = result {
        return Err(CentralChecksError::Proxy(exception.clone()));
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
        return team_obj_from_token(token)
            .map(Some)
            .map_err(|error| CentralChecksError::other(error.to_string()));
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
    team_obj_from_token(token)
        .map(Some)
        .map_err(|cause| CentralChecksError::other(cause.to_string()))
}

fn lookup_failure(error: &TeamLookupError) -> CentralChecksError {
    match error.http() {
        Some((status_code, _detail)) => CentralChecksError::http(error.to_string(), status_code),
        None => CentralChecksError::other(error.to_string()),
    }
}
