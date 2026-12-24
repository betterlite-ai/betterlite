use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::container_file_endpoints::call::ContainerFileCall;
use betterlite_core::api::container_router_calls::types::{
    ContainerCallError, ContainerReply, ContainerRouteType, ContainerSdkError,
};
use betterlite_openai::containers::container_file_http::ContainerFileUpload;

use super::args::{create_call, item_call, list_call};
use super::sdk::ContainerSdk;
use super::upload::take_upload;
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

// One Router container method: the generated file functions for the five file route types, B3369 and B3370 for the rest
pub(super) struct ContainerExecutor {
    pub(super) route: ContainerRouteType,
    pub(super) sdk: Arc<dyn ContainerSdk>,
}

#[async_trait]
impl GenericCallExecutor for ContainerExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let GenericRequest { mut args, .. } = request;
        let answer = match take_upload(&mut args) {
            Ok(file) => router_call(self.route, args, file, self.sdk.as_ref()).await,
            Err(error) => Err(error),
        };
        match answer {
            Ok(ContainerReply::Bytes(bytes)) => Ok(GenericOutcome::Bytes(bytes)),
            Ok(ContainerReply::Json(value)) => serde_json::from_value(value)
                .map(GenericOutcome::Json)
                .map_err(|_error| {
                    GenericError::from(FailureCause::Argument {
                        key: String::from("reply"),
                        expected: "a JSON value",
                    })
                }),
            Err(ContainerSdkError::Class(class)) => Err(GenericError::from(class)),
            Err(ContainerSdkError::Argument { key, expected }) => {
                Err(GenericError::from(FailureCause::Argument { key, expected }))
            }
        }
    }
}

// the item call with the upload the route sent, which only the upload function reads
fn file_args(
    map: RequestMap,
    file: Option<ContainerFileUpload>,
) -> Result<ContainerFileCall, ContainerSdkError> {
    let mut call = item_call(map)?;
    call.file = file;
    Ok(call)
}

// the function the Router registered under the route type's name
pub(super) async fn router_call(
    route: ContainerRouteType,
    map: RequestMap,
    file: Option<ContainerFileUpload>,
    sdk: &dyn ContainerSdk,
) -> Result<ContainerReply, ContainerSdkError> {
    match route {
        ContainerRouteType::Create => {
            Ok(ContainerReply::Json(sdk.create(create_call(map)?).await?))
        }
        ContainerRouteType::List => Ok(ContainerReply::Json(sdk.list(list_call(map)?).await?)),
        ContainerRouteType::Retrieve => {
            Ok(ContainerReply::Json(sdk.retrieve(item_call(map)?).await?))
        }
        ContainerRouteType::Delete => Ok(ContainerReply::Json(sdk.delete(item_call(map)?).await?)),
        ContainerRouteType::UploadFile
        | ContainerRouteType::ListFiles
        | ContainerRouteType::RetrieveFile
        | ContainerRouteType::DeleteFile
        | ContainerRouteType::RetrieveFileContent => {
            sdk.file_call(route.name(), file_args(map, file)?).await
        }
    }
}

// the litellm module function of the route type's name; the module exports six of the nine
pub(super) async fn direct_call(
    route: ContainerRouteType,
    map: RequestMap,
    file: Option<ContainerFileUpload>,
    sdk: &dyn ContainerSdk,
) -> Result<ContainerReply, ContainerCallError> {
    let reply = match route {
        ContainerRouteType::ListFiles => sdk.list_files(item_call(map)?).await?,
        ContainerRouteType::UploadFile => sdk.upload_file(file_args(map, file)?).await?,
        ContainerRouteType::Create
        | ContainerRouteType::List
        | ContainerRouteType::Retrieve
        | ContainerRouteType::Delete => return Ok(router_call(route, map, file, sdk).await?),
        ContainerRouteType::RetrieveFile
        | ContainerRouteType::DeleteFile
        | ContainerRouteType::RetrieveFileContent => {
            return Err(ContainerCallError::Unavailable(route.name().to_owned()));
        }
    };
    Ok(ContainerReply::Json(reply))
}
