use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer};
use betterlite_core::api::file_read_route::{FileMetadata, ListedResponse, built_page};
use betterlite_models::controls::call_params::TrustedCredentials;

use super::Flow;
use crate::api::file_read_route::ports::{FileReadFailure, FileReply, Operation, ReadCall};
use crate::api::file_read_route::request;

pub(in crate::api::file_read_route) async fn read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    operation: Operation,
    file_id: String,
    purpose: Option<String>,
    provider: &str,
    trusted: Option<TrustedCredentials>,
) -> Result<Option<FileReply>, FileReadFailure>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    let call = ReadCall {
        operation,
        file_id,
        purpose,
        kwargs: request::read_kwargs(&flow.data, provider),
        trusted,
    };
    flow.state.sdk.read(&call).await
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
