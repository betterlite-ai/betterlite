use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_provider_read::target::ReadAnswer;
use betterlite_core::api::file_read_route::restore_file_id;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::errors;
use super::flow::{self, Failure, Flow, Start};
use super::ports::{FileReadFailure, FileReply, Operation};
use super::request::{self, Query};
use super::team::TeamContext;
use crate::pre_call::route_type::RouteType;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;

const MANAGED_FILE_ID_PREFIX: &str = "litellm_proxy";

pub(super) async fn run<Catalog, Grants>(
    start: Start<'_, Catalog, Grants>,
    file_id: String,
    provider_path: Option<&str>,
    query: Query,
) -> Response
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = betterlite_error::proxy_exception::ProxyException>
        + Send
        + Sync
        + 'static,
{
    let mut data = JsonMap::new();
    data.insert(String::from("file_id"), JsonValue::String(file_id.clone()));
    let mut flow = Flow {
        state: start.state,
        principal: start.principal,
        auth: start.auth,
        key: start.key,
        parts: start.parts,
        operation: Operation::Retrieve,
        data,
        body_data: JsonMap::new(),
        hidden: JsonMap::new(),
        body: start.body,
    };
    match retrieve(&mut flow, &file_id, provider_path, &query).await {
        Ok(response) => response,
        Err(failure) => flow::failure::refuse(&mut flow, failure).await,
    }
}

async fn retrieve<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    file_id: &str,
    provider_path: Option<&str>,
    query: &Query,
) -> Result<Response, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = betterlite_error::proxy_exception::ProxyException>
        + Send
        + Sync
        + 'static,
{
    validate_managed_id(
        flow.state.require_managed_files,
        Some(file_id),
        ResourceKind::File,
        flow.state.managed_files.as_deref(),
        flow.principal,
    )
    .await
    .map_err(|error| Failure::Refused(errors::managed(&error)))?;
    flow.absorb().await?;
    let selected = flow.provider(provider_path, query, Some("openai"))?;
    let custom_llm_provider = selected.unwrap_or_else(|| String::from("openai"));
    flow.pre_call(RouteType::FileRetrieve).await?;

    let hints = request::model_hints(query, &flow.parts.headers);
    let routing = handle_model_based_routing(
        flow.state.catalog.as_deref(),
        flow.state.grants.as_ref(),
        &RoutingRequest {
            file_id,
            hints: &hints,
            check_file_id_encoding: true,
        },
        flow.principal,
    )
    .await
    .map_err(|error| Failure::Refused(errors::routing(error)))?;

    if routing.use_model_routing && routing.credentials.is_some() {
        let credentials = routing.credentials.unwrap_or_default();
        let provider =
            flow::provider::credentials_provider(&credentials).map_err(Failure::Refused)?;
        let mut data = request::typed(&flow.data);
        let trusted = prepare_data_with_credentials(
            &mut data,
            &credentials,
            routing.original_file_id.as_deref(),
            true,
        );
        flow.data = request::untyped(&data);
        let called = flow
            .data
            .get("file_id")
            .and_then(JsonValue::as_str)
            .map_or_else(|| file_id.to_owned(), str::to_owned);
        let answer =
            flow::dispatch::read(flow, Operation::Retrieve, called, None, &provider, trusted)
                .await
                .map_err(Failure::Refused)?;
        let model = routing.model.clone().unwrap_or_default();
        flow::routed_debug(
            Operation::Retrieve,
            &model,
            routing.original_file_id.as_deref(),
        );
        return finish(
            flow,
            answer,
            Some((file_id, routing.original_file_id.as_deref())),
        )
        .await;
    }

    if is_base64_encoded_unified_id(file_id, MANAGED_FILE_ID_PREFIX).is_some() {
        return Err(Failure::Refused(errors::managed_hook_missing()));
    }

    flow.data.remove("file_id");
    let mut data = request::typed(&flow.data);
    let team = TeamContext {
        credentials: CredentialSnapshot::new(Vec::new()),
    };
    apply_team_credentials(
        &mut data,
        flow.state.catalog.as_deref(),
        flow.principal,
        &custom_llm_provider,
        &team.get(),
    )
    .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
    flow.data = request::untyped(&data);
    let answer = flow::dispatch::read(
        flow,
        Operation::Retrieve,
        file_id.to_owned(),
        None,
        &custom_llm_provider,
        None,
    )
    .await
    .map_err(Failure::Refused)?;
    finish(flow, answer, None).await
}

async fn finish<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    answer: Option<FileReply>,
    restore: Option<(&str, Option<&str>)>,
) -> Result<Response, Failure> {
    let Some(mut reply) = answer else {
        return flow.finish(&JsonValue::Null);
    };
    if let ReadAnswer::File(file) = &mut reply.answer
        && let Some((requested, original)) = restore
    {
        restore_file_id(file.as_mut(), requested, original);
    }
    flow.hidden = reply.hidden;
    let body = flow::dispatch::listed_response(&reply.answer);
    flow.finish(&body)
}
