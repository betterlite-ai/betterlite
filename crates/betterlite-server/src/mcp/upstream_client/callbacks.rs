use super::ports::CallbackFactory;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::sdk_runtime::handler::{
    ElicitationRequest, ElicitationResponder, ElicitationResult, SamplingRequest,
    SamplingResponder, ServerRequestHandlers,
};
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities as EnabledCallbacks;
use betterlite_mcp::request_context::elicitation::{
    DownstreamElicitSession, ElicitAction, ElicitRequestParams, ElicitResult, FormElicitParams,
    FormMode, UrlElicitParams, UrlMode,
};
use betterlite_mcp::request_context::legacy_callbacks::{
    CallerCapture, CapturedElicitation, CapturedSampling, ElicitationCallback as _,
    SamplingCallback as _, SamplingHandler,
};
use betterlite_mcp::sampling_convert::response::SamplingResponse;
use betterlite_mcp::wire_compat::capabilities::policy::ClientCapabilities;
use rmcp::model::{ElicitationAction, ErrorData};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub struct LegacyCallbacks<S, E> {
    pub sampling: S,
    pub downstream: Option<E>,
    pub capabilities: Option<ClientCapabilities>,
}

struct Sampling<S>(CapturedSampling<UserAPIKeyAuth, S>);
struct Elicitation<E>(CapturedElicitation<E>);

impl<S> SamplingResponder for Sampling<S>
where
    S: SamplingHandler<
            UserAPIKeyAuth,
            Context = (),
            Params = SamplingRequest,
            Response = Result<SamplingResponse, ErrorData>,
        > + Send
        + Sync
        + 'static,
{
    fn respond<'call>(
        &'call self,
        request: SamplingRequest,
    ) -> Pin<Box<dyn Future<Output = Result<SamplingResponse, ErrorData>> + Send + 'call>> {
        Box::pin(async move { self.0.call(&(), &request).await })
    }
}

impl<E> ElicitationResponder for Elicitation<E>
where
    E: DownstreamElicitSession + Send + Sync + 'static,
{
    fn respond<'call>(
        &'call self,
        request: ElicitationRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ElicitationResult, ErrorData>> + Send + 'call>> {
        Box::pin(async move {
            // SDK and legacy callbacks have separate typed wire models; serde crosses that boundary.
            let input = match request {
                ElicitationRequest::Form {
                    message,
                    requested_schema,
                } => serde_json::to_vec(&(message, requested_schema)),
                ElicitationRequest::Url {
                    message,
                    url,
                    elicitation_id,
                } => {
                    let params = ElicitRequestParams::Url(UrlElicitParams {
                        mode: UrlMode::Url,
                        message,
                        url,
                        elicitation_id,
                    });
                    return reply(self.0.answer(&params).await);
                }
            }
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
            let (message, requested_schema) = serde_json::from_slice(&input)
                .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
            let params = ElicitRequestParams::Form(FormElicitParams {
                mode: FormMode::Form,
                message,
                requested_schema,
            });
            reply(self.0.answer(&params).await)
        })
    }
}

fn reply(result: ElicitResult) -> Result<ElicitationResult, ErrorData> {
    let action = match result.action {
        ElicitAction::Accept => ElicitationAction::Accept,
        ElicitAction::Decline => ElicitationAction::Decline,
        ElicitAction::Cancel => ElicitationAction::Cancel,
    };
    let encoded = serde_json::to_vec(&result.content)
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    let content = serde_json::from_slice(&encoded)
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    Ok(ElicitationResult { action, content })
}

impl<S, E> CallbackFactory for LegacyCallbacks<S, E>
where
    S: SamplingHandler<
            UserAPIKeyAuth,
            Context = (),
            Params = SamplingRequest,
            Response = Result<SamplingResponse, ErrorData>,
        > + Clone
        + Send
        + Sync
        + 'static,
    E: DownstreamElicitSession + Clone + Send + Sync + 'static,
{
    fn handlers(
        &self,
        caller: CallerCapture<UserAPIKeyAuth>,
        enabled: EnabledCallbacks,
    ) -> ServerRequestHandlers {
        ServerRequestHandlers {
            sampling: enabled.sampling.then(|| {
                let responder: Arc<dyn SamplingResponder> = Arc::new(Sampling(CapturedSampling {
                    handler: self.sampling.clone(),
                    caller,
                    default_model: None,
                }));
                responder
            }),
            elicitation: enabled.elicitation.then(|| {
                let responder: Arc<dyn ElicitationResponder> =
                    Arc::new(Elicitation(CapturedElicitation {
                        session: self.downstream.clone(),
                        capabilities: self.capabilities.clone(),
                    }));
                responder
            }),
        }
    }
}
