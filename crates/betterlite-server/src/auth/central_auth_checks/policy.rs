use std::collections::BTreeSet;
use std::mem;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_context_sources::budgets::model_names_for_budget_checks;
use betterlite_auth::auth_context_sources::context::{
    ModelContext, context_failure, get_model_from_request_context,
};
use betterlite_auth::auth_errors::conversion::{budget_details_exception, other_message_exception};
use betterlite_auth::auth_key_budgets::spend::SpendReadError;
use betterlite_auth::auth_model_budgets::checks::check_team_model_budget;
use betterlite_auth::auth_policy_support::team::{TeamFromTokenError, team_obj_from_token};
use betterlite_auth::auth_request_models::catalog::Collaborators;
use betterlite_auth::auth_request_models::sources::DispatchContext;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::input::{
    CentralPolicyChecks, CommonChecksRequest, ReservationRequest, SkipBudgetChecks, SkipRequest,
    TeamModelBudgetRequest,
};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_tokenizer::count::Counter;

use crate::auth::auth_common_checks::prefetch;
use crate::auth::auth_common_checks::rule::{CommonChecksRule, CommonChecksStageInput};
use crate::auth::auth_tenant_budgets::TenantBudgetRule;
use crate::auth::current_spend::spend_failure_exception;
use crate::auth::model_grant_intersection::GrantRule;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;

use super::facts::{RequestFacts, ReserveTargets, reserve, skip_checks};

pub(crate) struct ProductionPolicy {
    pub(crate) state: Arc<ServerState>,
    pub(crate) ports: Arc<CentralPorts>,
    pub(crate) stage: CommonChecksStageInput,
    pub(crate) release: Option<ReservationSlot<ReservationHandle>>,
    pub(crate) counter: Option<Arc<Counter>>,
}

#[async_trait]
impl CentralPolicyChecks for ProductionPolicy {
    async fn common_checks(
        &self,
        request: CommonChecksRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError> {
        let starting = request.token.clone();
        let rule = self.common_rule(&request);
        let mut stage = self.stage.clone();
        stage.rule = Some(Arc::clone(&rule));
        stage.body = mem::take(&mut *request.body);
        let checked = prefetch(&mut stage).await;
        *request.body = stage.body;
        checked.map_err(common_failure)?;
        Ok(rule.tenant.applied().unwrap_or(starting))
    }

    async fn team_model_budget(
        &self,
        request: TeamModelBudgetRequest<'_>,
    ) -> Result<(), CentralChecksError> {
        let Some(limiter) = self.state.auth_model_budgets.team_limiter.as_deref() else {
            return unchecked_team_budget(request.token);
        };
        let path_params = BTreeSet::new();
        let context = ModelContext {
            route: request.route,
            body: request.body,
            headers: Some(&self.stage.headers),
            query: Some(&self.stage.query),
            dispatch: DispatchContext {
                endpoint_marker: None,
                path_params: &path_params,
            },
            team_id: source_identity(request.token).team_id,
        };
        let resolver = &self.state.auth_request_models.resolver;
        let collaborators = Collaborators {
            catalog: Some(resolver.catalog.as_ref()),
            decoders: resolver.decoders.as_ref(),
        };
        let models = get_model_from_request_context(&context, &collaborators)
            .map_err(|error| CentralChecksError::Proxy(Box::new(context_failure(&error))))?;
        check_team_model_budget(
            limiter,
            request.token,
            &model_names_for_budget_checks(&models),
        )
        .await
        .map_err(|error| budget_failure(&error))
    }

    async fn reservation(
        &self,
        request: ReservationRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError> {
        let mut token = request.token;
        let headers = JsonObject::new();
        let query = JsonObject::new();
        let facts = RequestFacts {
            state: &self.state,
            body: request.body,
            resolver: self.state.auth_request_models.resolver.as_ref(),
            route: request.route,
            headers: &headers,
            query: &query,
            catalog: Some(self.ports.collaborators.pricing.as_ref()),
            release: self.release.as_ref(),
            reservation_counters: Some(self.ports.reservation_counters.as_ref()),
            counter: self.counter.as_ref(),
        };
        let targets = ReserveTargets {
            team: request.team,
            user: request.user,
            end_user: request.end_user,
            end_user_id: request.end_user_id,
        };
        reserve(&facts, &mut token, request.skip_budget_checks, targets)
            .await
            .map_err(CentralChecksError::Proxy)?;
        Ok(token)
    }
}

impl ProductionPolicy {
    pub(crate) fn common_rule(&self, request: &CommonChecksRequest<'_>) -> Arc<CommonChecksRule> {
        let collaborators = &self.ports.collaborators;
        Arc::new(CommonChecksRule {
            auth: Some(request.token.clone()),
            team: request.team.cloned(),
            team_cached: request.team_cached.cloned(),
            project: request.project.cloned(),
            user: request.user.cloned(),
            end_user: request.end_user.cloned(),
            global_spend: request.global_spend,
            skip_budget_checks: request.skip_budget_checks,
            catalog: Some(Arc::clone(&collaborators.pricing)),
            view: Some(Arc::clone(&collaborators.view)),
            provider: Some(Arc::clone(&collaborators.provider)),
            global_model_aliases: collaborators.global_model_aliases.clone(),
            team_lookup: Some(Arc::clone(&self.ports.team_lookup)),
            teams: Arc::clone(&self.ports.member_checks),
            tenant: self.tenant_rule(),
            grant: self.grant_rule(request),
            // B8646 fills the slot after the ports are built, so the rule reads it per call
            agent_access: self.state.auth_model_grants.source.clone(),
            user_alerts: Some(Arc::clone(&collaborators.user_alerts)),
            end_user_budget: Some(Arc::clone(&collaborators.end_user_budget)),
            team_org: Some(Arc::clone(&collaborators.team_org)),
            resources: Some(Arc::clone(&collaborators.resources)),
            registry: Arc::new(AgentRegistry::default()),
            reservation_counters: Some(Arc::clone(&self.ports.reservation_counters)),
        })
    }

    fn tenant_rule(&self) -> Arc<TenantBudgetRule> {
        let collaborators = &self.ports.collaborators;
        Arc::new(TenantBudgetRule {
            auth: None,
            team: None,
            project: None,
            matched_model_access_groups: Vec::new(),
            organizations: Some(Arc::clone(&self.ports.org)),
            cache: Some(Arc::clone(&collaborators.cache)),
            tags: Some(Arc::clone(&collaborators.tags)),
            groups: Some(Arc::clone(&collaborators.groups)),
            reader: Some(Arc::clone(&collaborators.spend)),
            alerts: Some(Arc::clone(&collaborators.tenant_alerts)),
            applied: Mutex::new(None),
        })
    }

    fn grant_rule(&self, request: &CommonChecksRequest<'_>) -> Arc<GrantRule> {
        let collaborators = &self.ports.collaborators;
        let token = request.token.clone();
        Arc::new(GrantRule {
            key: Some(token),
            team: request.team_cached.cloned(),
            project: request.project.cloned(),
            // B885's standalone stage loads the membership and owns the sink; common_checks stamps the token it returns
            membership: None,
            membership_loaded: false,
            models: None,
            sources: Some(Arc::clone(&collaborators.grants)),
            groups: Some(Arc::clone(&collaborators.serving)),
            sink: None,
        })
    }
}

impl SkipBudgetChecks for ProductionPolicy {
    fn skip(&self, request: &SkipRequest<'_>) -> Result<bool, CentralChecksError> {
        let facts = RequestFacts {
            state: &self.state,
            body: request.body,
            resolver: self.state.auth_request_models.resolver.as_ref(),
            route: request.route,
            headers: &self.stage.headers,
            query: &self.stage.query,
            catalog: Some(self.ports.collaborators.pricing.as_ref()),
            release: self.release.as_ref(),
            reservation_counters: Some(self.ports.reservation_counters.as_ref()),
            counter: self.counter.as_ref(),
        };
        skip_checks(&facts, request.token).map_err(CentralChecksError::Proxy)
    }
}

// CommonChecksError keeps its failure and its exception; a spend it cannot read becomes the 503
fn common_failure(error: CommonChecksError) -> CentralChecksError {
    match error {
        CommonChecksError::Failure(failure) => CentralChecksError::Failure(failure),
        CommonChecksError::Proxy(exception) => CentralChecksError::Proxy(exception),
        CommonChecksError::Spend(failure) => {
            CentralChecksError::Proxy(Box::new(spend_failure_exception(&failure)))
        }
    }
}

// LiteLLM returns early with no team or no team model budget; every other token cannot be checked yet
fn unchecked_team_budget(token: &UserAPIKeyAuth) -> Result<(), CentralChecksError> {
    match team_obj_from_token(token) {
        Ok(team) => {
            let model_max_budget = team.team.fields.model_max_budget.0;
            if model_max_budget.is_some_and(|budget| !budget.is_empty()) {
                return Err(unverifiable());
            }
            Ok(())
        }
        // no team_id is the early return; a team_models entry that is not a string hides a budget it may carry
        Err(TeamFromTokenError::MissingTeamId) => Ok(()),
        Err(TeamFromTokenError::NonStringModel { .. }) => Err(unverifiable()),
    }
}

// the same 503 the tenant checks give a spend they cannot read
fn unverifiable() -> CentralChecksError {
    let failure = SpendReadError::Unverifiable {
        counter_key: "team_model_max_budget".to_owned(),
    };
    CentralChecksError::Proxy(Box::new(spend_failure_exception(&failure)))
}

// auth_model_budgets::failure_exception: a budget rejection keeps its type, anything else is a 401
fn budget_failure(error: &ErrorClass) -> CentralChecksError {
    let exception = if let ErrorClass::BudgetExceeded(details) = error {
        budget_details_exception(details)
    } else {
        other_message_exception(&class_message(error))
    };
    CentralChecksError::Proxy(Box::new(exception))
}

pub(crate) mod tests;
