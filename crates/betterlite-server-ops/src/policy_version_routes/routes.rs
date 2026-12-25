use axum::Router;
use axum::routing::{delete as delete_method, get, put};
use betterlite_db::policy_versions::PolicyVersions;
use betterlite_policy::row_adapter::{PolicyTableSource, PolicyVersionTableSource};

mod compare;
mod create;
mod delete;
mod list;
mod status;

#[derive(Clone)]
pub struct PolicyVersionRoutesState<Client> {
    versions: Option<PolicyVersions<Client>>,
}

impl<Client> PolicyVersionRoutesState<Client> {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8669 composes the router and builds its state through this constructor
    pub const fn new(versions: Option<PolicyVersions<Client>>) -> Self {
        Self { versions }
    }
}

pub fn routes<Client>(state: PolicyVersionRoutesState<Client>) -> Router
where
    Client: PolicyTableSource + PolicyVersionTableSource + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(
            "/policies/name/{policy_name}/versions",
            get(list::list_versions::<Client>).post(create::create_version::<Client>),
        )
        .route(
            "/policies/{policy_id}/status",
            put(status::update_status::<Client>),
        )
        .route(
            "/policies/compare",
            get(compare::compare_versions::<Client>),
        )
        .route(
            "/policies/name/{policy_name}/all-versions",
            delete_method(delete::delete_versions::<Client>),
        )
        .with_state(state)
}
