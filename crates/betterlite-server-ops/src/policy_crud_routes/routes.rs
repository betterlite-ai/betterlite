use std::sync::Arc;

use axum::Router as AxumRouter;
use axum::extract::Extension;

use super::attachment_routes::attachment_router;
use super::policy_list::policy_list_router;
use super::policy_routes::policy_router;
use super::{PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState};
use betterlite_server_base::auth_context::AuthContext;

pub(super) type Caller = Option<Extension<AuthContext>>;

pub fn routes<Client, Guardrails, Database, Router>(
    state: PolicyCrudState<Client, Guardrails, Database, Router>,
) -> AxumRouter
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
{
    policy_list_router::<Client, Guardrails, Database, Router>()
        .merge(policy_router::<Client, Guardrails, Database, Router>())
        .merge(attachment_router::<Client, Guardrails, Database, Router>())
        .with_state(Arc::new(state))
}
