use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use crate::budget_services::BudgetServices;
use crate::state::ServerState;
use crate::state::auth_backend_dispatch::StoreAgentIdentity;
use crate::state::jwt_provisioning::build::build;
use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_backend_dispatch::ports::{
    ModelFacts, ModelRequest, ModelResolver, Ports, ProjectLookup, UserBudgets,
};
use betterlite_auth::auth_errors::conversion::{
    AuthFailure, budget_details_exception, other_message_exception,
};
use betterlite_auth::auth_model_budgets::checks::check_user_model_budget;
use betterlite_auth::auth_model_budgets::limits::UserModelBudgetLimiter;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::auth_pricing::catalog::PricingCatalog;
use betterlite_auth::auth_pricing::zero_cost::is_model_cost_zero;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_request_models::catalog::RequestModelResolver;
use betterlite_auth::auth_request_models::sources::{DispatchContext, RequestSnapshot};
use betterlite_auth::central_auth_checks::fetch::{CentralFetches, SlotFailure};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::Payload;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use serde::Deserialize;

pub(super) fn complete(
    state: &Arc<ServerState>,
    ports: &mut Ports,
) -> Result<(), Box<AuthFailure>> {
    let built = build(state)?;
    let dispatch = &state.auth_backend_dispatch;
    if dispatch.database || dispatch.settings.mapping_configured {
        ports.agents.get_or_insert_with(|| {
            Arc::new(StoreAgentIdentity {
                client: built.store.clone(),
                cache: built.cache.clone(),
            })
        });
    }
    ports.models.get_or_insert_with(|| {
        Arc::new(Models {
            resolver: Arc::clone(&state.auth_request_models.resolver),
            pricing: Arc::clone(&built.central.collaborators.pricing),
        })
    });
    ports
        .projects
        .get_or_insert_with(|| Arc::new(Projects(Arc::clone(&built.central.fetches))));
    ports.budgets.get_or_insert_with(|| {
        Arc::new(Budgets {
            limiter: state.auth_model_budgets.user_limiter.clone(),
            services: Arc::clone(&state.virtual_key_auth.central_ports.budget),
        })
    });
    Ok(())
}

struct Models {
    resolver: Arc<RequestModelResolver>,
    pricing: Arc<dyn PricingCatalog>,
}

#[async_trait]
impl ModelResolver for Models {
    async fn resolve(&self, request: ModelRequest<'_>) -> Result<ModelFacts, AuthFailure> {
        let ModelRequest {
            request: facts,
            team_id,
        } = request;
        let headers = facts
            .headers
            .iter()
            .map(|(key, value)| (key.clone(), Json::Text(value.clone())))
            .collect();
        let snapshot = RequestSnapshot {
            route: facts.route,
            body: facts.body,
            headers: Some(&headers),
            query: Some(facts.query),
            dispatch: DispatchContext {
                endpoint_marker: None,
                path_params: &BTreeSet::new(),
            },
            team_id,
        };
        let models = self
            .resolver
            .resolve(&snapshot)
            .map_err(|error| AuthFailure::Other {
                message: error.to_string(),
                param: None,
            })?;
        let zero_cost = is_model_cost_zero(&models, Some(self.pricing.as_ref()));
        let budget_names = match models {
            RequestedModels::None => Vec::new(),
            RequestedModels::One(name) => vec![name],
            RequestedModels::Many(names) => names,
        };
        Ok(ModelFacts {
            label: budget_names.join(","),
            budget_names,
            zero_cost,
        })
    }
}

struct Projects(Arc<dyn CentralFetches>);

#[async_trait]
impl ProjectLookup for Projects {
    async fn find(&self, project_id: &str) -> Result<Option<CachedProject>, AuthFailure> {
        self.0
            .project(project_id)
            .await
            .map_err(|error| match error {
                SlotFailure::Raised(exception) | SlotFailure::Http(exception) => {
                    AuthFailure::Proxy {
                        exception: *exception,
                        invalid_virtual_key: false,
                    }
                }
                SlotFailure::Swallowed(message) => AuthFailure::Other {
                    message,
                    param: None,
                },
            })
    }
}

struct Budgets {
    limiter: Option<Arc<dyn UserModelBudgetLimiter>>,
    services: Arc<Mutex<Option<Arc<BudgetServices>>>>,
}

#[async_trait]
impl UserBudgets for Budgets {
    async fn check(&self, token: &UserAPIKeyAuth, models: &[String]) -> Result<(), AuthFailure> {
        let text =
            serde_json::to_string(token).map_err(|error| *errors::missing(&error.to_string()))?;
        let subject: BudgetSubject =
            serde_json::from_str(&text).map_err(|error| *errors::missing(&error.to_string()))?;
        if subject.user_id.is_none()
            || subject
                .user_model_max_budget
                .as_ref()
                .is_none_or(|budget| budget.0.is_empty())
            || models.is_empty()
        {
            return Ok(());
        }
        let limiter = self.limiter().map_err(|error| *error)?;
        check_user_model_budget(limiter.as_ref(), token, models)
            .await
            .map_err(|error| {
                let exception = if let ErrorClass::BudgetExceeded(details) = &error {
                    budget_details_exception(details)
                } else {
                    other_message_exception(&class_message(&error))
                };
                AuthFailure::Proxy {
                    exception,
                    invalid_virtual_key: false,
                }
            })
    }
}

#[derive(Deserialize)]
struct BudgetSubject {
    user_id: Option<String>,
    user_model_max_budget: Option<Payload>,
}

impl Budgets {
    fn limiter(&self) -> Result<Arc<dyn UserModelBudgetLimiter>, Box<AuthFailure>> {
        self.limiter
            .clone()
            .or_else(|| {
                self.services
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .map(|services| services.user_limiter())
            })
            .ok_or_else(|| errors::missing("JWT user model budget services are unavailable"))
    }
}
