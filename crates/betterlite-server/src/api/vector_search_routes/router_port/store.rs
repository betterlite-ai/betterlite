use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::router_call_contract::error::GenericError;
use tokio::sync::OnceCell;

use super::{Endpoint, VectorStoreExecutor, reraised};
use crate::api::vector_search_routes::leg::leg_arguments;
use crate::api::vector_search_routes::processing::invoke;
use crate::api::vector_search_routes::sdk::Pending;
use crate::api::vector_search_routes::{Routes, Stores};
use crate::api::vector_store_routes::executor::{Action, execute};
use crate::messages_call::plan::route_input;
use crate::pre_call::route_type::RouteType;

impl Routes {
    pub(in crate::api) async fn route_store(
        &self,
        action: Action,
        key: &UserAPIKeyAuth,
        prepared: &Object,
        fields: &Object,
    ) -> Option<Result<Json, GenericError>> {
        let router = self.router.as_deref()?;
        // Plan against the caller's original overrides, before named credentials were filled.
        let name = <&str>::from(RouteType::from(action));
        let input = route_input(name, prepared, auth_is_proxy_admin(key), None);
        match action {
            Action::Retrieve => router.retrieve(fields.clone(), &input).await,
            Action::List => router.list(fields.clone(), &input).await,
            Action::Delete => router.delete(fields.clone(), &input).await,
            Action::Update => None,
        }
    }
}

impl VectorStoreExecutor {
    pub(super) async fn run(
        &self,
        stores: &Stores,
        arguments: JsonValue,
        mut logging: LoggingState,
    ) -> Result<Json, GenericError> {
        let server = self.state.server.as_ref();
        let redactor = &server.executor.redactor;
        match self.endpoint {
            Endpoint::SearchCreate(route) => {
                let (args, provider) = leg_arguments(arguments)?;
                Box::pin(invoke(server, stores, route, args, &mut logging))
                    .await
                    .map_err(|error| reraised(&error, redactor, &provider))
            }
            Endpoint::Store(action) => {
                let failure = OnceCell::new();
                let source = Pending {
                    server,
                    pool: &stores.clients,
                    failure: &failure,
                    studio_create: None,
                    verify: None,
                };
                let result = execute(server, source, action, arguments, logging).await;
                match failure.into_inner() {
                    Some(error) => Err(reraised(&error, redactor, "")),
                    None => result,
                }
            }
        }
    }
}
