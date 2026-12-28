use std::sync::Arc;

use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingRequest, authorized_credentials, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_read_route::{
    ListedResponse, PROVIDER_OR_TARGET_MESSAGE, ROUTER_NOT_INITIALIZED_MESSAGE,
    TARGET_NAMES_MESSAGE, TargetSelection, select_target,
};
use betterlite_core::api::file_routing_ids::legacy::validate_file_list_limit;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::errors;
use super::flow::{self, Failure, Flow, Start};
use super::ports::{FileReadFailure, FileReadState, FileReply, Operation};
use super::request::{self, Query};
use super::team::TeamContext;
use crate::api::managed_file_routes::validate_provider_path;
use crate::pre_call::route_type::RouteType;

pub(super) trait FileListCatalog: CredentialCatalog + Send + Sync + 'static {}

impl<Catalog> FileListCatalog for Catalog where Catalog: CredentialCatalog + Send + Sync + 'static {}

pub(super) trait FileListGrants<Catalog>:
    ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static
where
    Catalog: FileListCatalog,
{
}

impl<Catalog, Grants> FileListGrants<Catalog> for Grants
where
    Catalog: FileListCatalog,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
}

pub(super) async fn run<Catalog, Grants>(
    start: Start<'_, Catalog, Grants>,
    provider_path: Option<&str>,
    query: Query,
) -> Response
where
    Catalog: FileListCatalog,
    Grants: FileListGrants<Catalog>,
{
    let mut flow = Flow {
        state: start.state,
        principal: start.principal,
        auth: start.auth,
        key: start.key,
        parts: start.parts,
        operation: Operation::List,
        data: JsonMap::new(),
        body_data: JsonMap::new(),
        hidden: JsonMap::new(),
        body: start.body,
    };
    match flow.list(provider_path, &query).await {
        Ok(response) => response,
        Err(failure) => {
            flow::failure::refuse(
                Arc::clone(&flow.state.hooks),
                flow.data,
                flow.operation,
                failure,
            )
            .await
        }
    }
}

enum CredentialInput {
    Model(JsonObject),
    Team(String),
}

enum CredentialTarget<'target> {
    Model(&'target str),
    Team(String),
}

impl<Catalog, Grants> Flow<'_, Catalog, Grants>
where
    Catalog: FileListCatalog,
    Grants: FileListGrants<Catalog>,
{
    async fn list(
        &mut self,
        provider_path: Option<&str>,
        query: &Query,
    ) -> Result<Response, Failure> {
        validate_file_list_limit(query.limit)
            .map_err(|error| Failure::Refused(errors::invalid_limit(error)))?;
        self.absorb().await?;
        self.pre_call(RouteType::ListFineTuningJobs).await?;

        let (routed_model, read_reply) = self.route_read(provider_path, query).await?;
        if let Some(model) = routed_model {
            flow::routed_debug(Operation::List, &model, None);
        }
        let Some(reply) = read_reply else {
            return Err(Failure::Refused(errors::http(
                500,
                PROVIDER_OR_TARGET_MESSAGE,
            )));
        };
        self.hidden = reply.hidden;
        let body = flow::dispatch::listed_response(&reply.answer);
        self.finish_list(body).await
    }

    async fn route_read(
        &mut self,
        provider_path: Option<&str>,
        query: &Query,
    ) -> Result<(Option<String>, Option<FileReply>), Failure> {
        let hints = request::model_hints(query, &self.parts.headers);
        let routing = handle_model_based_routing(
            self.state.catalog.as_deref(),
            self.state.grants.as_ref(),
            &RoutingRequest {
                file_id: "",
                hints: &hints,
                check_file_id_encoding: false,
            },
            self.principal,
        )
        .await
        .map_err(|error| Failure::Refused(errors::routing(error)))?;
        let model = routing.model.clone().filter(|_| routing.use_model_routing);
        let credentials = match routing
            .use_model_routing
            .then_some(routing.credentials)
            .flatten()
        {
            Some(credentials) => CredentialInput::Model(credentials),
            None => match self.target_credentials(provider_path, query)? {
                CredentialTarget::Model(target) => {
                    Self::credentials_for_target(self.state, self.principal, target).await?
                }
                CredentialTarget::Team(provider) => CredentialInput::Team(provider),
            },
        };
        let reply = self.credential_read(query, credentials).await?;
        Ok((model, reply))
    }

    fn target_credentials<'query>(
        &self,
        provider_path: Option<&str>,
        query: &'query Query,
    ) -> Result<CredentialTarget<'query>, Failure> {
        match select_target(query.target_model_names.as_deref()) {
            TargetSelection::One(target) => Ok(CredentialTarget::Model(target)),
            TargetSelection::Many => Err(Failure::Refused(errors::http(400, TARGET_NAMES_MESSAGE))),
            TargetSelection::Missing => {
                validate_provider_path(provider_path)
                    .map_err(|error| Failure::Refused(FileReadFailure::Proxy(error)))?;
                let provider = self
                    .provider(provider_path, query, None)?
                    .unwrap_or_else(|| String::from("openai"));
                Ok(CredentialTarget::Team(provider))
            }
        }
    }

    async fn credentials_for_target(
        state: &FileReadState<Catalog, Grants>,
        principal: &Principal,
        target: &str,
    ) -> Result<CredentialInput, Failure> {
        if state.catalog.is_none() {
            return Err(Failure::Refused(errors::http(
                500,
                ROUTER_NOT_INITIALIZED_MESSAGE,
            )));
        }
        authorized_credentials(
            state.catalog.as_deref(),
            state.grants.as_ref(),
            target,
            principal,
            "file list",
        )
        .await
        .map(CredentialInput::Model)
        .map_err(|error| Failure::Refused(errors::routing(error)))
    }
    async fn credential_read(
        &mut self,
        query: &Query,
        input: CredentialInput,
    ) -> Result<Option<FileReply>, Failure> {
        let mut data = request::typed(&self.data);
        let (provider, trusted) = self.prepare_credentials(&mut data, input)?;
        self.data = request::untyped(&data);
        flow::dispatch::read(
            self.state,
            &self.data,
            flow::dispatch::ReadRequest {
                operation: Operation::List,
                file_id: String::new(),
                purpose: query.purpose.clone(),
                provider: &provider,
                trusted,
            },
        )
        .await
        .map_err(Failure::Refused)
    }

    fn prepare_credentials(
        &self,
        data: &mut JsonObject,
        input: CredentialInput,
    ) -> Result<(String, Option<TrustedCredentials>), Failure> {
        match input {
            CredentialInput::Model(credentials) => {
                let provider =
                    flow::provider::credentials_provider(&credentials).map_err(Failure::Refused)?;
                let trusted = prepare_data_with_credentials(data, &credentials, None, true);
                Ok((provider, trusted))
            }
            CredentialInput::Team(provider) => {
                let team = TeamContext {
                    credentials: CredentialSnapshot::new(Vec::new()),
                };
                apply_team_credentials(
                    data,
                    self.state.catalog.as_deref(),
                    self.principal,
                    &provider,
                    &team.get(),
                )
                .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
                Ok((provider, None))
            }
        }
    }

    async fn finish_list(&mut self, mut body: ListedResponse) -> Result<Response, Failure> {
        let replaced = self
            .state
            .hooks
            .success(&mut self.data, &body)
            .await
            .map_err(Failure::Refused)?;
        if let Some(ListedResponse::File(file)) = replaced {
            body = ListedResponse::File(file);
            self.hidden = JsonMap::new();
        }
        self.finish(&body)
    }
}
