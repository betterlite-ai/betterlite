use std::sync::{Arc, Mutex};

use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use tokio::sync::OnceCell;

use super::{Endpoint, StoreContext, VectorStoreExecutor, reraised};
use crate::api::vector_search_routes::Stores;
use crate::api::vector_search_routes::leg::leg_arguments;
use crate::api::vector_search_routes::processing::invoke;
use crate::api::vector_search_routes::sdk::Pending;
use crate::api::vector_store_routes::executor::{Action, execute};
use crate::api::vector_store_routes::{Call, sdk};
use crate::messages_call::plan::route_input;
use crate::pre_call::route_type::RouteType;

impl Call<'_> {
    pub(in crate::api) async fn route_store(
        &self,
        action: Action,
        logging: &Arc<Mutex<LoggingState>>,
        prepared: &Object,
        fields: &Object,
    ) -> Option<Result<Json, GenericError>> {
        let router = self.state.router.as_deref()?;
        let context = StoreContext {
            caller: Arc::new(self.key.clone()),
            logging: LoggingHandle {
                state: Arc::clone(logging),
                correlation: Arc::default(),
                deferred: Arc::default(),
            },
        };
        let name = <&str>::from(RouteType::from(action));
        let input = route_input(name, prepared, auth_is_proxy_admin(self.key), None);
        match action {
            Action::Retrieve => router.retrieve(fields.clone(), &input, context).await,
            Action::List => router.list(fields.clone(), &input, context).await,
            Action::Delete => router.delete(fields.clone(), &input, context).await,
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
                let bound = sdk::bind(stores, arguments).map_err(|error| {
                    let details = ResponseDetails::for_provider(error.to_string(), None, "");
                    ErrorClass::BadRequest(Box::new(details))
                })?;
                let result = execute(server, source, action, bound, logging).await;
                match failure.into_inner() {
                    Some(error) => Err(reraised(&error, redactor, "")),
                    None => result,
                }
            }
        }
    }
}
