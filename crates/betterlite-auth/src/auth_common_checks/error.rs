use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

use crate::agent_access_groups::error::AccessGroupsError;
use crate::agent_caller::error::AgentCallerError;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::KeyBudgetError;
use crate::auth_key_budgets::key_budget::Denial;
use crate::auth_key_budgets::spend::SpendReadError;
use crate::auth_model_grants::error::AgentModelGrantsError;
use crate::auth_org_lookup::error::proxy_exception as org_lookup_exception;
use crate::auth_pricing::project::ProjectError;
use crate::auth_resource_grants::vector_store::VectorStoreCheckError;
use crate::auth_tenant_budgets::error::TenantBudgetError;
use crate::entity_model_access::error::EntityModelAccessError;
use crate::model_grant_intersection::error::IntersectionError;
use crate::team_budget_admission::error::{TeamBudgetError, membership_failure};

// What stops common_checks before its next step: a mapped auth failure, a dependency's own ProxyException, or a spend read.
#[derive(Debug, Error)]
pub enum CommonChecksError {
    #[error(transparent)]
    Failure(Box<AuthFailure>),
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    #[error(transparent)]
    Spend(#[from] SpendReadError),
}

// the box keeps the error under result_large_err's 128-byte limit
impl From<AuthFailure> for CommonChecksError {
    fn from(failure: AuthFailure) -> Self {
        Self::Failure(Box::new(failure))
    }
}

impl CommonChecksError {
    #[must_use]
    pub fn other(message: String) -> Self {
        Self::Failure(Box::new(AuthFailure::Other {
            message,
            param: None,
        }))
    }

    // BudgetExceededError keeps its status and its exact message
    #[must_use]
    pub fn denial(denial: &Denial) -> Self {
        Self::Failure(Box::new(AuthFailure::BudgetExceeded {
            message: denial.message.clone(),
            status_code: Some(denial.status_code),
            llm_provider: String::new(),
        }))
    }

    #[must_use]
    pub fn team_budget(error: TeamBudgetError) -> Self {
        let message = error.to_string();
        match error {
            TeamBudgetError::Denied(denial) => Self::denial(&denial),
            TeamBudgetError::ModelDenied(denial) => {
                Self::Proxy(Box::new(denial.as_proxy_exception().clone()))
            }
            TeamBudgetError::Spend(failure) => Self::Spend(failure),
            TeamBudgetError::Membership(membership) => {
                Self::Failure(Box::new(membership_failure(&membership)))
            }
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
                Self::Proxy(Box::new(denial.as_proxy_exception().clone()))
            }
            EntityModelAccessError::Member(budget) => Self::team_budget(*budget),
            EntityModelAccessError::Project(lookup) => {
                Self::Proxy(Box::new(org_lookup_exception(&lookup)))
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
                Self::Proxy(Box::new(denial.as_proxy_exception().clone()))
            }
            AgentModelGrantsError::Entity(entity) => Self::entity_model(*entity),
            AgentModelGrantsError::Ceiling(groups) => match *groups {
                AccessGroupsError::Read { source, .. } => {
                    Self::Failure(Box::new(IntersectionError::Team(*source).as_auth_failure()))
                }
            },
            AgentModelGrantsError::Caller(caller) => match *caller {
                AgentCallerError::Team { source, .. } => {
                    Self::Failure(Box::new(IntersectionError::Team(*source).as_auth_failure()))
                }
                caller_failure @ (AgentCallerError::User { .. } | AgentCallerError::Record(_)) => {
                    Self::other(caller_failure.to_string())
                }
            },
            AgentModelGrantsError::RecurseDepth { .. } | AgentModelGrantsError::Unavailable => {
                Self::other(message)
            }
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
        if let KeyBudgetError::Denied(denial) = &error {
            return Self::denial(denial);
        }
        if let KeyBudgetError::Spend(failure) = error {
            return Self::Spend(failure);
        }
        Self::other(message)
    }

    #[must_use]
    pub fn vector(error: VectorStoreCheckError) -> Self {
        match error {
            VectorStoreCheckError::Denied(denial) => Self::Proxy(denial),
            VectorStoreCheckError::Lookup(failure) => Self::other(failure.to_string()),
        }
    }
}
