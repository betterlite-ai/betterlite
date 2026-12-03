use super::{handler::CreateState, stream};
use crate::api::responses_read_routes::{
    error::{denial_response, failure_response, internal},
    processor::ProviderFailure,
};
use crate::auth::auth_identity::AuthContext;
use crate::first_byte_sse::ProducedResponse;
use axum::{Json, response::IntoResponse as _};
use betterlite_core::operation::responses::ResponsesAnswer;

pub(super) async fn answer(
    state: &CreateState,
    created: ResponsesAnswer,
    context: Option<&AuthContext>,
    background: bool,
) -> ProducedResponse {
    let plain = match created {
        ResponsesAnswer::Responses(mut stamped) => {
            let response = &mut stamped.response;
            if background && matches!(response.status.as_deref(), Some("queued" | "in_progress")) {
                let missing = format!("No module named '{}{}'", "litellm_", "enterprise");
                return ProducedResponse::Plain(failure_response(
                    &ProviderFailure::status(500, missing),
                    None,
                ));
            }
            if let Some(context) = context
                && let Err(error) = state.read.policy.encrypt(response, &context.principal)
            {
                return ProducedResponse::Plain(denial_response(
                    error.to_string(),
                    error.status_code(),
                    None,
                ));
            }
            Json(response).into_response()
        }
        ResponsesAnswer::Chat(_) => internal("unexpected unadapted chat response"),
        ResponsesAnswer::Raw(raw) => Json(raw).into_response(),
        ResponsesAnswer::Live(live) => return stream::answer(*live, state, context.cloned()).await,
        ResponsesAnswer::Synthetic(value) => match stream::synthetic(*value) {
            Ok(live) => return stream::answer(live, state, context.cloned()).await,
            Err(error) => internal(&error.to_string()),
        },
    };
    ProducedResponse::Plain(plain)
}
