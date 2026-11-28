use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

use crate::auth_errors::conversion::{AuthFailure, budget_details_exception};
use crate::auth_key_budgets::KeyBudgetError;
use crate::auth_key_budgets::key_budget::Denial;
use crate::auth_key_budgets::spend::SpendReadError;
use crate::auth_model_grants::error::AgentModelGrantsError;
use crate::auth_org_lookup::error::proxy_exception as org_lookup_exception;
use crate::auth_policy_support::guardrails::GuardrailCheckError;
use crate::auth_policy_support::tools::ToolCheckError;
use crate::auth_pricing::project::ProjectError;
use crate::auth_request_models::catalog::CatalogError;
use crate::auth_resource_grants::vector_store::VectorStoreCheckError;
use crate::auth_tenant_budgets::error::TenantBudgetError;
use crate::entity_model_access::error::EntityModelAccessError;
use crate::membership_load::error::MembershipLoadError;
use crate::organization_route_policy::error::RoutePolicyError;
use crate::team_budget_admission::error::{TeamBudgetError, membership_failure};

// What stops common_checks before its next step: a mapped auth failure, a dependency's own ProxyException, or a spend read.
#[derive(Debug, Error)]
pub enum CommonChecksError {
    #[error(transparent)]
    Failure(#[from] AuthFailure),
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    #[error(transparent)]
    Spend(#[from] SpendReadError),
}

impl CommonChecksError {
    #[must_use]
    pub fn other(message: String) -> Self {
        Self::Failure(AuthFailure::Other {
            message,
            param: None,
        })
    }

    #[must_use]
    pub fn from_proxy(exception: ProxyException) -> Self {
        Self::Proxy(Box::new(exception))
    }

    // BudgetExceededError keeps its status and its exact message
    #[must_use]
    pub fn denial(denial: &Denial) -> Self {
        Self::Failure(AuthFailure::BudgetExceeded {
            message: denial.message.clone(),
            status_code: Some(denial.status_code),
            llm_provider: String::new(),
        })
    }

    #[must_use]
    pub fn exceeded(details: &BudgetExceededDetails) -> Self {
        Self::Proxy(Box::new(budget_details_exception(details)))
    }

    #[must_use]
    pub fn catalog(error: &CatalogError) -> Self {
        Self::other(error.to_string())
    }

    #[must_use]
    pub fn membership(error: &MembershipLoadError) -> Self {
        Self::Failure(membership_failure(error))
    }

    #[must_use]
    pub fn team_budget(error: TeamBudgetError) -> Self {
        let message = error.to_string();
        match error {
            TeamBudgetError::Denied(denial) => Self::denial(&denial),
            TeamBudgetError::ModelDenied(denial) => {
                Self::from_proxy(denial.as_proxy_exception().clone())
            }
            TeamBudgetError::Spend(failure) => Self::Spend(failure),
            TeamBudgetError::Membership(membership) => Self::membership(&membership),
            TeamBudgetError::DefaultBudget(_) | TeamBudgetError::RecurseDepth { .. } => {
                Self::other(message)
            }
        }
    }

    #[must_use]
    pub fn entity_model(error: EntityModelAccessError) -> Self {
        let message = error.to_string();
        match error {
            EntityModelAccessError::Denied(denial) => {
                Self::from_proxy(denial.as_proxy_exception().clone())
            }
            EntityModelAccessError::Member(budget) => Self::team_budget(*budget),
            EntityModelAccessError::Project(lookup) => {
                Self::from_proxy(org_lookup_exception(&lookup))
            }
            EntityModelAccessError::RecurseDepth { .. } | EntityModelAccessError::TeamRow(_) => {
                Self::other(message)
            }
        }
    }

    #[must_use]
    pub fn agent_grants(error: AgentModelGrantsError) -> Self {
        let message = error.to_string();
        match error {
            AgentModelGrantsError::Denied(denial) => {
                Self::from_proxy(denial.as_proxy_exception().clone())
            }
            AgentModelGrantsError::Entity(entity) => Self::entity_model(*entity),
            AgentModelGrantsError::RecurseDepth { .. }
            | AgentModelGrantsError::Ceiling(_)
            | AgentModelGrantsError::Caller(_)
            | AgentModelGrantsError::Unavailable => Self::other(message),
        }
    }

    #[must_use]
    pub fn project(error: ProjectError) -> Self {
        let message = error.to_string();
        match error {
            ProjectError::Blocked { .. } => Self::other(message),
            ProjectError::Grant(grant) => Self::entity_model(*grant),
            ProjectError::Budget(budget) => Self::tenant(*budget),
        }
    }

    #[must_use]
    pub fn tenant(error: TenantBudgetError) -> Self {
        let message = error.to_string();
        match error {
            TenantBudgetError::Denied(denial) => Self::denial(&denial),
            TenantBudgetError::Spend(failure) => Self::Spend(failure),
            TenantBudgetError::Tag(_) => Self::other(message),
        }
    }

    #[must_use]
    pub fn key_budget(error: KeyBudgetError) -> Self {
        let message = error.to_string();
        match error {
            KeyBudgetError::Denied(denial) => Self::denial(&denial),
            KeyBudgetError::Spend(failure) => Self::Spend(failure),
            KeyBudgetError::Window(_) | KeyBudgetError::Alert(_) => Self::other(message),
        }
    }

    #[must_use]
    pub fn guardrail(error: GuardrailCheckError) -> Self {
        Self::Failure(error.into_auth_failure())
    }

    #[must_use]
    pub fn tool(error: ToolCheckError) -> Self {
        Self::from_proxy(error.into_proxy_exception())
    }

    #[must_use]
    pub fn organization(error: RoutePolicyError) -> Self {
        Self::from_proxy(error.into_proxy_exception())
    }

    #[must_use]
    pub fn vector(error: VectorStoreCheckError) -> Self {
        match error {
            VectorStoreCheckError::Denied(denial) => Self::Proxy(denial),
            VectorStoreCheckError::Lookup(failure) => Self::other(failure.to_string()),
        }
    }
}
