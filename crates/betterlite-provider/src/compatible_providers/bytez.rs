use super::CompatibleRequest;
use super::error::BindingError;
use super::wire::sensitive_headers;
use crate::bytez_stream_call::BytezStreamCall;
use crate::bytez_stream_call::error::BytezStreamError;
use crate::bytez_stream_call::stream::BytezCustomStream;
use crate::operation::OperationError;
use betterlite_config::sections::compatible_provider_settings::{CompatibleIdentity, Settings};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::bytez_wire::messages::RawMessage;
use betterlite_openai::bytez_wire::{environment, params, request};
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

pub struct BytezContext<'call> {
    pub messages: &'call [RawMessage],
    pub optional_params: &'call Object,
    pub api_key: Option<&'call SecretString>,
    pub settings: &'call Settings,
    pub drop_params: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum BytezDispatchError {
    #[error(transparent)]
    Binding(#[from] BindingError),
    #[error(transparent)]
    Stream(#[from] BytezStreamError),
}

pub async fn stream<'call>(
    selector: CompatibleRequest,
    mut call: BytezStreamCall<'call>,
    context: &BytezContext<'_>,
) -> Result<BytezCustomStream<'call>, BytezDispatchError> {
    if selector.provider != ProviderId::Bytez {
        return Err(BytezDispatchError::Binding(BindingError::Operation(
            OperationError::UnsupportedOperation {
                provider: selector.provider.to_string(),
                operation: String::from("Bytez stream"),
            },
        )));
    }
    let (_, key) =
        context
            .settings
            .resolve_identity(CompatibleIdentity::Bytez, None, context.api_key);
    let headers = environment::validate_environment(Headers::new(), context.messages, key.as_ref())
        .map_err(BindingError::from)?;
    call.headers = sensitive_headers(&headers)?;
    call.url = environment::complete_url(&call.model).map_err(BindingError::from)?;
    call.provider = String::from("bytez");
    let optional =
        params::map_openai_params(context.optional_params, Object::new(), context.drop_params)
            .map_err(BindingError::from)?;
    call.body = request::request_body(context.messages, &optional).map_err(BindingError::from)?;
    Ok(call.open().await?)
}
