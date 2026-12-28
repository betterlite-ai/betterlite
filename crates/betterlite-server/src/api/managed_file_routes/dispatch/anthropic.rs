use super::{Failure, Resource, refused};
use betterlite_anthropic::files::request::{FileCall, FilesClient};
use betterlite_anthropic::files::{api::FilesApi, error::FilesError};
use betterlite_core::messages_host_binding::live::{AnthropicReads, anthropic_settings};
use betterlite_openai::files::records::FileDeleted;
use chrono::{DateTime, Utc};
use http::HeaderMap;

pub(super) async fn delete(resource: &Resource<'_>) -> Result<FileDeleted, Failure> {
    let shared = &resource.server.shared;
    let reads = AnthropicReads {
        key: resource.params.api_key.is_none(),
        base: resource.params.api_base.is_none(),
    };
    let settings = anthropic_settings(&shared.live_secrets, reads)
        .await
        .map_err(|error| refused(500, &error))?;
    let client = FilesClient {
        api_key: resource.params.api_key.cloned(),
        api_base: resource.params.api_base.map(str::to_owned),
        settings,
        timeout: resource.deadline,
    };
    let service = FilesApi {
        transport: shared.client.clone(),
        clock: || DateTime::<Utc>::from((resource.now)()).timestamp(),
    };
    let call = FileCall {
        file_id: resource.id,
        headers: &HeaderMap::new(),
    };
    let result = service.delete_file(&client, &call).await;
    result.map_err(|error| match error {
        FilesError::Provider(provider) => refused(provider.status_code, &provider.message),
        other => refused(500, &other),
    })
}
