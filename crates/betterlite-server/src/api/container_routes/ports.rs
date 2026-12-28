use async_trait::async_trait;
use betterlite_prompts::arguments::json::Object as JsonObject;

use super::error::{ContainerRouteError, OwnerError};
use crate::auth::auth_identity::AuthContext;

// the list request list_owned_containers filters: the client's cursor and limit, the caller and the route's provider pick
#[derive(Clone, Copy)]
pub struct OwnedList<'call> {
    pub after: Option<&'call str>,
    pub limit: Option<i64>,
    pub caller: &'call AuthContext,
    pub provider: &'call str,
}

// list_containers' fetch_page: one common processing call per page
#[async_trait]
pub trait ContainerPages: Send + Sync {
    async fn fetch_page(
        &self,
        after: Option<String>,
        limit: Option<i64>,
    ) -> Result<JsonObject, ContainerRouteError>;
}

// B3362's list_owned_containers and record_container_owner, injected so the routes run without a database
#[async_trait]
pub trait ContainerOwners: Send + Sync {
    async fn list_owned(
        &self,
        pages: &dyn ContainerPages,
        list: OwnedList<'_>,
    ) -> Result<JsonObject, ContainerRouteError>;

    // answers the reply it was given once the owner row is written
    async fn record_owner(
        &self,
        reply: &JsonObject,
        caller: &AuthContext,
        provider: &str,
    ) -> Result<JsonObject, OwnerError>;
}
