use std::sync::PoisonError;

use betterlite_core::api::vector_file_http_write::config::OpenAiFileWriteConfig;
use betterlite_core::api::vector_file_http_write::error::FileWriteError;
use betterlite_core::api::vector_file_http_write::service::{
    PreparedWrite, WriteDeps, prepare as prepare_write, send as send_write,
};
use betterlite_core::api::vector_file_write::service::{
    WriteCall as ServiceWriteCall, WriteService,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;

use super::session::SessionCore;
use super::source::{ProxiedSource, SilentSink};

// The provider's HTTP write service, with B1074's prepared call, its deadline and its answer
impl WriteService for SessionCore {
    async fn write(&self, call: &ServiceWriteCall<'_>) -> Result<Json, FileWriteError> {
        let config = self.configs.write_config();
        let deps = WriteDeps {
            config: &config,
            source: &self.source,
            supplied: None,
        };
        let prepared = prepared_write(self, &deps, call)?;
        send_write(prepared).await
    }
}

// The prepared update or delete call: its pre-call runs under the session's logging guard, which ends before the send
fn prepared_write<'call>(
    core: &'call SessionCore,
    deps: &'call WriteDeps<'call, OpenAiFileWriteConfig<'call>, ProxiedSource>,
    call: &ServiceWriteCall<'_>,
) -> Result<PreparedWrite<'call, OpenAiFileWriteConfig<'call>, ProxiedSource>, FileWriteError> {
    let transport = call.transport();
    let sink = SilentSink;
    let env = core.pre_post(&sink);
    let mut state = call.logging.lock().unwrap_or_else(PoisonError::into_inner);
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    let prepared = prepare_write(deps, call.mode, &transport, &mut log)?;
    drop(state);
    Ok(prepared)
}
