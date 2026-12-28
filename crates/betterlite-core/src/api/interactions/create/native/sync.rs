use super::{NativeSyncDeps, PreparedNative, record_call};
use crate::api::agents::item::error::ProviderFailure;
use crate::api::interactions::create::error::InteractionCreateError;
use crate::api::interactions::create::prepare::Prepared;
use crate::api::interactions::create::request::InteractionCreateRequest;
use crate::api::interactions::utils::selection::InteractionsProvider;
use betterlite_http::interactions::create::synchronous::create_interaction;
use betterlite_http::interactions::create::{CreateInteractionConfig, CreateOutcome};
use std::error::Error as StdError;
type SyncCreateResult<Output, Stream, Provider, Call> =
    Result<CreateOutcome<Output, Stream>, InteractionCreateError<Provider, Call>>;
pub(crate) fn call_sync<Config, Call>(
    config: &Config,
    deps: NativeSyncDeps<'_>,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
    kind: InteractionsProvider,
) -> SyncCreateResult<Config::Output, Config::SyncStream, Config::Error, Call>
where
    Config: CreateInteractionConfig,
    Config::Error: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let NativeSyncDeps {
        clients,
        http,
        logging,
        endpoint,
        now,
    } = deps;
    record_call(logging, prepared)?;
    let native = PreparedNative::new::<Config, Call>(request, prepared, endpoint, now())?;
    let sent = native.sent(request, prepared, kind);
    create_interaction(config, clients, http, None, &sent)
        .map_err(|error| InteractionCreateError::Native(Box::new(error)))
}
