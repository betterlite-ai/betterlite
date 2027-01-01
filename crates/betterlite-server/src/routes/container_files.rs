mod processing;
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
use betterlite_openai::api::container_contracts::catalog::{CatalogError, container_endpoints};
use betterlite_openai::containers::container_file_http::ContainerFileHttpError;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use thiserror::Error;

use self::processing::FileProcessing;
use super::with_request_timeout;
use crate::api::container_file_requests::ports::OwnershipAccess;
use crate::api::container_file_requests::requests::ContainerFileRequests;
use crate::api::container_file_routes::{self, ContainerFileRoutes};
use crate::api::container_routes::{self, ContainerRoutes};
use crate::app::inference::containers::{ContainerRequests, FailedPage};
use crate::state::ServerState;

#[derive(Debug, Error)]
enum SetupError {
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Method(#[from] ContainerFileHttpError),
    #[error(transparent)]
    Ownership(#[from] ContainerOwnershipError),
    #[error(transparent)]
    Executors(#[from] DuplicateCallType),
}

impl ContainerFileRoutes {
    pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
        match mount(state) {
            Ok(routes) => with_request_timeout(routes.layer(Extension(FailedPage::default()))),
            Err(error) => {
                tracing::error!(%error, "container file routes could not start");
                ContainerRoutes::routes(state)
            }
        }
    }
}

fn mount(state: &Arc<ServerState>) -> Result<Router, SetupError> {
    let store = state
        .shared
        .db
        .as_ref()
        .map(Arc::clone)
        .map(RoutedStores::writer_only);
    let start = Instant::now();
    let ownership = ContainerOwnership::new(
        Objects(store),
        Arc::new(move || start.elapsed().as_secs_f64()),
    )?;
    // Recording a new container replaces both cached misses, including misses from file requests.
    let owners = Arc::new(OwnershipAccess { ownership });
    let containers = ContainerRoutes {
        access: Arc::<OwnershipAccess<Objects>>::clone(&owners),
        owners,
        processing: Arc::new(FileProcessing(ContainerRequests::new(state)?)),
        limits: ApiLimits::default(),
    };
    let files = ContainerFileRoutes {
        catalog: container_endpoints()?,
        requests: ContainerFileRequests {
            access: Arc::clone(&containers.access),
            processing: Arc::clone(&containers.processing),
        },
    };
    Ok(container_routes::router(containers).merge(container_file_routes::router(files)?))
}

// Ownership must see the writer immediately after a container is created. Prisma borrows it per query.
struct Objects(Option<RoutedStores>);

impl Objects {
    fn table(&self) -> PrismaContainerObjects<'_> {
        PrismaContainerObjects::new(
            self.0.as_ref().map(RoutedStores::client),
            redis_config_change_publisher(None),
        )
    }
}

impl ContainerObjectTable for Objects {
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
