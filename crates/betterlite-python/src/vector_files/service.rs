use std::sync::PoisonError;

use betterlite_core::api::vector_file_create::service::{FileCall as ServiceFileCall, FileService};
use betterlite_core::api::vector_file_http_create_list::config::OpenAiFilesConfig;
use betterlite_core::api::vector_file_http_create_list::error::FileTransportError;
use betterlite_core::api::vector_file_http_create_list::service::{
    FileDeps, PreparedFile, prepare as prepare_files, send as send_files,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;

use super::session::SessionCore;
use super::source::{ProxiedSource, SilentSink};

// The provider's HTTP create/list service, with B1072's prepared call and its answer
impl FileService for SessionCore {
    async fn file(&self, call: &ServiceFileCall<'_>) -> Result<Json, FileTransportError> {
        let config = self.configs.files_config();
        let deps = FileDeps {
            config: &config,
            source: &self.source,
            supplied: None,
        };
        let prepared = prepared_file(self, &deps, call)?;
        send_files(prepared).await
    }
}

// The prepared create or list call: its pre-call runs under the session's logging guard, which ends before the send
fn prepared_file<'call>(
    core: &'call SessionCore,
    deps: &'call FileDeps<'call, OpenAiFilesConfig<'call>, ProxiedSource>,
    call: &ServiceFileCall<'_>,
) -> Result<PreparedFile<'call, OpenAiFilesConfig<'call>, ProxiedSource>, FileTransportError> {
    let transport = call.transport();
    let sink = SilentSink;
    let env = core.pre_post(&sink);
    let mut state = call.logging.lock().unwrap_or_else(PoisonError::into_inner);
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    let prepared = prepare_files(deps, call.mode, &transport, &mut log)?;
    drop(state);
    Ok(prepared)
}
