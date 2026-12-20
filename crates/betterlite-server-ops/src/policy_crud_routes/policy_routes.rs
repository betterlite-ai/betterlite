use std::sync::Arc;

use axum::Router as AxumRouter;
use axum::routing::{get, post};

use super::policy_create::create_policy;
use super::policy_delete::delete_policy;
use super::policy_get::get_policy;
use super::policy_resolved_guardrails::resolved_guardrails;
use super::policy_update::update_policy;
use super::{PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState};

pub(super) fn policy_router<Client, Guardrails, Database, Router>()
-> AxumRouter<Arc<PolicyCrudState<Client, Guardrails, Database, Router>>>
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    AxumRouter::new()
        .route(
            "/policies",
            post(create_policy::<Client, Guardrails, Database, Router>),
        )
        .route(
            "/policies/{policy_id}",
            get(get_policy::<Client, Guardrails, Database, Router>)
                .put(update_policy::<Client, Guardrails, Database, Router>)
                .delete(delete_policy::<Client, Guardrails, Database, Router>),
        )
        .route(
            "/policies/{policy_id}/resolved-guardrails",
            get(resolved_guardrails::<Client, Guardrails, Database, Router>),
        )
}
