use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

use crate::auth_end_users::defaults::key_end_user_budget_id;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::error::CentralChecksError;
use super::exemptions::{ExemptionInput, exemption};
use super::fetch::{self, Fetched};
use super::input::{
    CentralChecksDeps, CentralChecksInput, CommonChecksRequest, ReservationRequest, SkipRequest,
    TeamModelBudgetRequest,
};
use super::stamps;

// In pinned order: exemptions, end-user id, the five fetches, stamps, skip, metadata, counters, checked block.
pub async fn run_centralized_common_checks(
    input: &mut CentralChecksInput<'_>,
    deps: &CentralChecksDeps<'_>,
) -> Result<(), CentralChecksError> {
    if exempt(input) {
        return Ok(());
    }
    let key_budget_id =
        key_end_user_budget_id(Some(&input.token.view.token.metadata)).map(str::to_owned);
    let end_user_id = end_user_id(input, deps, key_budget_id.as_deref()).await?;
    let fetched = fetch::gather(
        deps.fetches,
        input.token,
        end_user_id.as_deref(),
        deps.outage,
    )
    .await?;
    let user = stamp_token(input, &fetched, end_user_id.as_deref(), deps).await?;
    let skip = deps.skip.skip(&SkipRequest {
        route: input.route,
        body: input.request_data,
        token: input.token,
    })?;
    deps.metadata.pre_seed(input.request_data, input.route);
    deps.metadata
        .apply_header_tags(input.request_data, input.headers);
    deps.counters.bind(input.token, end_user_id.as_deref());
    let rows = Rows {
        fetched: &fetched,
        user: &user,
        end_user_id: end_user_id.as_deref(),
        skip,
    };
    let outcome = checked(input, deps, &rows).await;
    deps.counters.release();
    outcome
}

// The token common checks read: inherited team and user rows, the admin overlay, the project and the end-user ceiling.
async fn stamp_token(
    input: &mut CentralChecksInput<'_>,
    fetched: &Fetched,
    end_user_id: Option<&str>,
    deps: &CentralChecksDeps<'_>,
) -> Result<Option<LiteLLMUserTable>, CentralChecksError> {
    stamps::carry_and_inherit(
        input.token,
        fetched.team.as_ref(),
        fetched.user.as_ref(),
        deps.org,
        deps.outage,
    )
    .await?;
    let mut user = fetched.user.clone();
    stamps::replace_proxy_admin(input.token, &mut user);
    stamps::copy_project(input.token, fetched.project.as_ref());
    stamps::overlay_budget(
        input.token,
        fetched.end_user.as_ref(),
        end_user_id,
        input.database,
        deps.default_budget,
    )
    .await?;
    Ok(user)
}

fn exempt(input: &CentralChecksInput<'_>) -> bool {
    exemption(&ExemptionInput {
        route: input.route,
        force_virtual_key_checks: input.force_virtual_key_checks,
        settings: input.settings,
        additional_public_route: input.additional_public_route,
        no_auth_dev_mode: input.no_auth_dev_mode,
        custom_auth_configured: input.custom_auth_configured,
    })
    .skips()
}

// the token's own end-user id wins; otherwise the request supplies a raw id that B880 resolves and may stamp
async fn end_user_id(
    input: &mut CentralChecksInput<'_>,
    deps: &CentralChecksDeps<'_>,
    key_budget_id: Option<&str>,
) -> Result<Option<String>, CentralChecksError> {
    let Some(existing) = input.token.view.end_user_id.clone() else {
        let raw = deps.end_users.raw_id(input.request_data, input.headers);
        let resolved = deps
            .end_users
            .resolve(raw.as_deref(), key_budget_id)
            .await?;
        if resolved.is_some() && key_budget_id.is_some() {
            input.token.view.end_user_id.clone_from(&resolved);
        }
        return Ok(resolved);
    };
    Ok(Some(existing))
}

// the rows the checked block reads, borrowed apart from the body and token it also mutates
struct Rows<'rows> {
    fetched: &'rows Fetched,
    user: &'rows Option<LiteLLMUserTable>,
    end_user_id: Option<&'rows str>,
    skip: bool,
}

// the try block: common_checks, then the team model budget unless skipped, then the reservation handoff
async fn checked(
    input: &mut CentralChecksInput<'_>,
    deps: &CentralChecksDeps<'_>,
    rows: &Rows<'_>,
) -> Result<(), CentralChecksError> {
    let fetched = rows.fetched;
    let team_cached: Option<&LiteLLMTeamTableCachedObj> = fetched.team.as_ref();
    let token = apply_common_checks(input, deps, rows, team_cached).await?;
    *input.token = token;
    if !rows.skip {
        deps.policy
            .team_model_budget(TeamModelBudgetRequest {
                route: input.route,
                body: input.request_data,
                token: input.token,
            })
            .await?;
    }
    let token = apply_reservation(input, deps, rows, team_cached).await?;
    *input.token = token;
    Ok(())
}

async fn apply_common_checks(
    input: &mut CentralChecksInput<'_>,
    deps: &CentralChecksDeps<'_>,
    rows: &Rows<'_>,
    team_cached: Option<&LiteLLMTeamTableCachedObj>,
) -> Result<UserAPIKeyAuth, CentralChecksError> {
    deps.policy
        .common_checks(CommonChecksRequest {
            route: input.route,
            method: input.method,
            headers: input.headers,
            query: input.query,
            body: input.request_data,
            token: input.token.clone(),
            team: team_cached.map(|cached| &cached.team),
            team_cached,
            user: rows.user.as_ref(),
            project: rows.fetched.project.as_ref(),
            end_user: rows.fetched.end_user.as_ref(),
            global_spend: rows.fetched.global_spend,
            skip_budget_checks: rows.skip,
        })
        .await
}

async fn apply_reservation(
    input: &mut CentralChecksInput<'_>,
    deps: &CentralChecksDeps<'_>,
    rows: &Rows<'_>,
    team_cached: Option<&LiteLLMTeamTableCachedObj>,
) -> Result<UserAPIKeyAuth, CentralChecksError> {
    deps.policy
        .reservation(ReservationRequest {
            route: input.route,
            body: input.request_data,
            token: input.token.clone(),
            team: team_cached.map(|cached| &cached.team),
            user: rows.user.as_ref(),
            end_user_id: rows.end_user_id,
            end_user: rows.fetched.end_user.as_ref(),
            skip_budget_checks: rows.skip,
        })
        .await
}
