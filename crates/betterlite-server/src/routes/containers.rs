mod tests;

use std::sync::Arc;
use std::time::Instant;

use axum::{Extension, Router};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::container_ownership::ContainerOwnership;
use betterlite_core::api::container_ownership::errors::ContainerOwnershipError;
use betterlite_core::api::container_ownership::repository::{
    ContainerObjectTable, ContainerOwnerRow, ContainerOwnerUpdate, ContainerOwnerWrite,
    PrismaContainerObjects,
};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use thiserror::Error;

use crate::api::container_file_requests::ports::OwnershipAccess;
use crate::api::container_routes::{ContainerRoutes, router};
use crate::app::inference::containers::{ContainerRequests, FailedPage};
use crate::routes::with_request_timeout;
use crate::state::ServerState;

#[derive(Debug, Error)]
enum SetupError {
    #[error(transparent)]
    Ownership(#[from] ContainerOwnershipError),
    #[error(transparent)]
    Executors(#[from] DuplicateCallType),
}

impl ContainerRoutes {
    pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
        match Self::build(state) {
            Ok(routes) => {
                with_request_timeout(router(routes).layer(Extension(FailedPage::default())))
            }
            Err(error) => {
                tracing::error!(%error, "container routes could not start");
                Router::new()
            }
        }
    }

    fn build(state: &Arc<ServerState>) -> Result<Self, SetupError> {
        let db = state
            .shared
            .db
            .as_ref()
            .map(Arc::clone)
            .map(RoutedStores::writer_only);
        let start = Instant::now();
        let ownership =
            ContainerOwnership::new(Rows(db), Arc::new(move || start.elapsed().as_secs_f64()))?;
        let access = Arc::new(OwnershipAccess { ownership });
        Ok(Self {
            owners: Arc::<OwnershipAccess<Rows>>::clone(&access),
            access,
            processing: Arc::new(ContainerRequests::new(state)?),
            limits: ApiLimits::default(),
        })
    }
}

// Prisma borrows a store for one query, while the ownership caches live for the lifetime of the router.
struct Rows(Option<RoutedStores>);

impl Rows {
    fn table(&self) -> PrismaContainerObjects<'_> {
        PrismaContainerObjects::new(
            self.0.as_ref().map(RoutedStores::client),
            redis_config_change_publisher(None),
        )
    }
}

impl ContainerObjectTable for Rows {
    fn availability(&self) -> Result<(), TableError> {
        self.table().availability()
    }

    async fn find_row(
        &self,
        model_object_id: &str,
        file_purpose: Option<&str>,
    ) -> Result<Option<ContainerOwnerRow>, TableError> {
        self.table().find_row(model_object_id, file_purpose).await
    }

    async fn find_owned(&self, owner_scopes: Vec<String>) -> Result<Vec<String>, TableError> {
        self.table().find_owned(owner_scopes).await
    }

    async fn create(&self, write: ContainerOwnerWrite) -> Result<(), TableError> {
        self.table().create(write).await
    }

    async fn update(&self, update: ContainerOwnerUpdate) -> Result<(), TableError> {
        self.table().update(update).await
    }
}
