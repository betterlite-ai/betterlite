use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use tokio_util::task::TaskTracker;

use crate::list_api::problem::ManagementProblem;
use crate::management_envelopes::MANAGEMENT_V1_PREFIX;
use crate::user_contracts::bulk_delete::{BulkDeleteUserRequest, UserDeleteResult};
use crate::user_contracts::bulk_new::{BulkNewUserItem, BulkNewUserResponse};

mod handlers;
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum Failure<E> {
    #[error(transparent)]
    Problem(#[from] ManagementProblem),
    #[error("bulk user collaborator failed")]
    Exception(#[source] E),
}

pub struct Call<'call> {
    pub auth: &'call UserAPIKeyAuth,
    pub tasks: &'call TaskTracker,
}

#[async_trait]
pub trait BulkUsers: Send + Sync + 'static {
    type Error: Error + Send + Sync + 'static;

    async fn create(
        &self,
        users: &[BulkNewUserItem],
        call: &Call<'_>,
    ) -> Result<BulkNewUserResponse, Failure<Self::Error>>;

    async fn delete(
        &self,
        data: &BulkDeleteUserRequest,
        call: &Call<'_>,
        changed_by: Option<&str>,
    ) -> Result<Vec<UserDeleteResult>, Failure<Self::Error>>;
}

pub fn routes<B: BulkUsers>(backend: Option<B>) -> Router {
    Router::new()
        .route(
            &format!("{MANAGEMENT_V1_PREFIX}/users/bulk"),
            post(handlers::create::<B>),
        )
        .route(
            &format!("{MANAGEMENT_V1_PREFIX}/users/bulk_delete"),
            post(handlers::delete::<B>),
        )
        .with_state(Arc::new(backend))
}
