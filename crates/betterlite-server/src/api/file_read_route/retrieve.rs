use axum::body::Body;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_provider_read::target::ReadAnswer;
use betterlite_core::api::file_read_route::{
    FileMetadata, FilePageBody, ListedResponse, restore_file_id,
};
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::errors;
use super::flow::{self, Failure, Flow, Start, TeamContext};
use super::ports::{FileReadFailure, FileReply, Operation, ReadCall};
use super::request::{self, Query};
use crate::pre_call::route_type::RouteType;

const MANAGED_FILE_ID_PREFIX: &str = "litellm_proxy";

pub(super) async fn run<Catalog, Grants>(
    start: Start<'_, Catalog, Grants>,
    file_id: String,
    provider_path: Option<&str>,
    query: Query,
) -> Response
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
{
    let mut flow = Flow {
        state: start.state,
        principal: start.caller.principal,
        auth: start.caller.auth,
        key: start.key,
        parts: start.parts,
        operation: Operation::Retrieve,
        data: flow::initial_data(&file_id),
        hidden: JsonMap::new(),
    };
    match retrieve(&mut flow, &file_id, provider_path, &query, start.body).await {
        Ok(response) => response,
        Err(failure) => flow::refuse(&flow, failure).await,
    }
}

async fn retrieve<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    file_id: &str,
    provider_path: Option<&str>,
    query: &Query,
    incoming: Body,
) -> Result<Response, Failure>
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
{
    flow.validate_managed(file_id).await?;
    flow.absorb(incoming).await?;
    let selected = flow.provider(provider_path, query, Some("openai"))?;
    let custom_llm_provider = selected.unwrap_or_else(|| String::from("openai"));
    flow.pre_call(RouteType::FileRetrieve).await?;

    let hints = request::model_hints(&flow.data, query, &flow.parts.headers);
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
        let provider = flow::credentials_provider(&credentials).map_err(Failure::Refused)?;
        let mut data = request::typed(&flow.data);
        let trusted = prepare_data_with_credentials(
            &mut data,
            &credentials,
            routing.original_file_id.as_deref(),
            true,
        );
        flow.data = request::untyped(&data);
        let called = called_file_id(&flow.data).unwrap_or_else(|| file_id.to_owned());
        let answer = read(flow, Operation::Retrieve, called, None, &provider, trusted).await?;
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
        // the MIT build registers no managed files hook, so the branch's first check answers
        return Err(Failure::Refused(errors::managed_hook_missing()));
    }

    // Remove file_id from data: litellm.afile_retrieve takes it as its own argument
    flow.data.remove("file_id");
    let mut data = request::typed(&flow.data);
    let team = TeamContext::new();
    apply_team_credentials(
        &mut data,
        flow.state.catalog.as_deref(),
        flow.principal,
        &custom_llm_provider,
        &team.get(),
    )
    .map_err(|error| Failure::Refused(errors::team(error)))?;
    flow.data = request::untyped(&data);

    let answer = read(
        flow,
        Operation::Retrieve,
        file_id.to_owned(),
        None,
        &custom_llm_provider,
        None,
    )
    .await?;
    finish(flow, answer, None).await
}

// The OpenAI object answers as itself; a page keeps the shape its provider built.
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
    let body = flow::listed_response(&reply.answer);
    flow.finish(&body)
}

fn called_file_id(data: &JsonMap) -> Option<String> {
    data.get("file_id")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

async fn read<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    operation: Operation,
    file_id: String,
    purpose: Option<String>,
    provider: &str,
    trusted: Option<TrustedCredentials>,
) -> Result<Option<FileReply>, Failure> {
    let call = ReadCall {
        operation,
        file_id,
        purpose,
        kwargs: request::read_kwargs(&flow.data, provider),
        trusted,
    };
    flow.state.sdk.read(&call).await.map_err(Failure::Refused)
}
