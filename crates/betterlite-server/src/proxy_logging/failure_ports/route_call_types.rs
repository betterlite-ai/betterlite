use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::RouteCatalog;

use crate::failure_hook::ports::RouteCallTypes;

// LiteLLM's get_call_types_for_route over the pinned route metadata catalog
pub struct CatalogRouteCallTypes {
    pub catalog: RouteCatalog,
}

impl RouteCallTypes for CatalogRouteCallTypes {
    fn call_types_for(&self, route: &str) -> Option<Vec<CallType>> {
        match self.catalog.call_types_for(route) {
            Ok(call_types) => call_types.map(<[CallType]>::to_vec),
            Err(error) => {
                tracing::debug!(%error, route, "the route has no call type in the pinned catalog");
                None
            }
        }
    }
}
