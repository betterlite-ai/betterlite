use super::Compatible;
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use std::fmt::Display;
use std::future::Future;

// Client, provider config and shared session are distinct injected ports, not provider registries.
pub struct Context<Client, Config, Session> {
    pub operation: OperationRequest,
    pub deployment: Deployment,
    pub catalog: CatalogCapabilities,
    pub client: Option<Client>,
    pub provider_config: Option<Config>,
    pub shared_session: Option<Session>,
    pub headers: Headers,
    pub acompletion: bool,
}

pub trait Handler<Client, Config, Session> {
    type Output;
    type Error: Display;
    type Pending: Future<Output = Result<Self::Output, Self::Error>>;
    fn begin(
        &mut self,
        context: Context<Client, Config, Session>,
        prepared: PreparedRequest,
    ) -> Result<Self::Pending, Self::Error>;
}

pub enum Event<'call> {
    Failure {
        original_error: &'call dyn Display,
        headers: &'call Headers,
    },
    Returned {
        async_handle: bool,
        headers: &'call Headers,
    },
}

pub trait Logger {
    fn post_call(&mut self, event: Event<'_>);
}

#[derive(Debug, thiserror::Error)]
pub enum DispatchError<Failure> {
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error("{0}")]
    Handler(Failure),
}

pub async fn dispatch<Client, Config, Session, Port, Log>(
    selector: OperationRequest,
    mut context: Context<Client, Config, Session>,
    handler: &mut Port,
    logger: &mut Log,
) -> Result<Port::Output, DispatchError<Port::Error>>
where
    Port: Handler<Client, Config, Session>,
    Log: Logger,
{
    let OperationRequest::Compatible(selected) = selector else {
        return Err(DispatchError::Operation(
            OperationError::UnsupportedOperation {
                provider: ProviderId::OpenaiLike.to_string(),
                operation: String::from("dispatch selector"),
            },
        ));
    };
    let prepared = prepare_context(selected.provider, &mut context)?;
    let headers = context.headers.clone();
    let asynchronous = context.acompletion;
    let pending = match handler.begin(context, prepared) {
        Ok(result) => result,
        Err(error) => {
            if matches!(selected.provider, ProviderId::Deepseek | ProviderId::Heroku) {
                logger.post_call(Event::Failure {
                    original_error: &error,
                    headers: &headers,
                });
            }
            return Err(DispatchError::Handler(error));
        }
    };
    if selected.provider == ProviderId::Cometapi {
        logger.post_call(Event::Returned {
            async_handle: asynchronous,
            headers: &headers,
        });
    }
    pending.await.map_err(DispatchError::Handler)
}

fn prepare_context<Client, Config, Session>(
    provider: ProviderId,
    context: &mut Context<Client, Config, Session>,
) -> Result<PreparedRequest, OperationError> {
    let compatible = Compatible { provider };
    context.deployment = super::execution::effective_deployment(&compatible, &context.deployment)?;
    if provider == ProviderId::GradientAi {
        context.client = None;
        context.provider_config = None;
    }
    if matches!(
        provider,
        ProviderId::Compactifai | ProviderId::Datarobot | ProviderId::Gdc | ProviderId::Bytez
    ) {
        context.shared_session = None;
    }
    compatible.prepare(&context.operation, &context.deployment, &context.catalog)
}
