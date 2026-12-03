use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer};
use betterlite_core::api::file_read_route::{FileMetadata, ListedResponse, built_page};
use betterlite_models::controls::call_params::TrustedCredentials;

use betterlite_core::api::file_provider_read::ReadKwargs;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::file_read_route::ports::{
    FileReadFailure, FileReadState, FileReply, Operation, ReadCall,
};
use crate::api::file_read_route::request;

pub(in crate::api::file_read_route) struct ReadRequest<'a> {
    pub(in crate::api::file_read_route) operation: Operation,
    pub(in crate::api::file_read_route) file_id: String,
    pub(in crate::api::file_read_route) purpose: Option<String>,
    pub(in crate::api::file_read_route) provider: &'a str,
    pub(in crate::api::file_read_route) trusted: Option<TrustedCredentials>,
}

pub(in crate::api::file_read_route) async fn read<Catalog, Grants>(
    state: &FileReadState<Catalog, Grants>,
    data: &JsonMap,
    request: ReadRequest<'_>,
) -> Result<Option<FileReply>, FileReadFailure>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    let call = ReadCall {
        operation: request.operation,
        file_id: request.file_id,
        purpose: request.purpose,
        kwargs: request::read_kwargs(data, request.provider),
        trusted: request.trusted,
    };
    state.sdk.read(&call).await
}

pub(in crate::api::file_read_route) fn listed_response(answer: &ReadAnswer) -> ListedResponse {
    match answer {
        ReadAnswer::File(file) => ListedResponse::File(FileMetadata::from(file.as_ref())),
        ReadAnswer::Listing(FileListing::Files(files)) => ListedResponse::Built(built_page(files)),
        ReadAnswer::Listing(FileListing::Page(page)) => {
            ListedResponse::Passed(page.as_ref().clone())
        }
    }
}
