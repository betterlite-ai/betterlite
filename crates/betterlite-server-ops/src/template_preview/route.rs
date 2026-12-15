use std::{convert::Infallible, panic::Location, sync::Arc};

use super::{
    overall::{Action, overall_action},
    request::decode_template_test,
    run::{ContentFilterRunner, GuardrailTestResultEntry, TemplatePreview},
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::State,
    response::{IntoResponse as _, Response},
    routing::post,
};
use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::{auth_context::AuthContext, error_body::denial_response};
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use serde::Serialize;

#[derive(Serialize)]
struct TestPolicyTemplateResponse<'text> {
    overall_action: Action,
    results: Vec<GuardrailTestResultEntry<'text>>,
}

// B8790 binds the server's exception handler and its shared diagnostics at mount time.
pub type ProxyHandler = dyn Fn(&str, &'static Location<'static>) -> ProxyException + Send + Sync;

struct PreviewState<Runner> {
    preview: TemplatePreview<Runner>,
    handle_exception_on_proxy: Arc<ProxyHandler>,
}

pub fn routes<Runner>(
    preview: TemplatePreview<Runner>,
    handle_exception_on_proxy: Arc<ProxyHandler>,
) -> Router
where
    Runner: ContentFilterRunner,
{
    Router::new()
        .route("/policy/templates/test", post(test_template::<Runner>))
        .with_state(Arc::new(PreviewState {
            preview,
            handle_exception_on_proxy,
        }))
}

async fn test_template<Runner>(
    State(state): State<Arc<PreviewState<Runner>>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response
where
    Runner: ContentFilterRunner,
{
    let request = match decode_template_test(&body) {
        Ok(data) => data,
        Err(error) => return error.into_response(),
    };
    let key = caller.and_then(|auth| auth.0.principal.source_key.0);
    let auth = match default_management_auth(key.as_ref()) {
        Ok(value) => value,
        Err(error) => {
            return denial_response(&(state.handle_exception_on_proxy)(
                &error.to_string(),
                Location::caller(),
            ));
        }
    };
    let limits = ApiLimits::default();
    let settings = Settings::default();
    let deps = no_effect_deps(&settings, &limits, &NoEffects, &auth);
    let call = ManagementCall {
        function_name: "test_policy_template",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let text = &request.text;
    let answer = management_endpoint_wrapper(call, deps, async {
        let results = state
            .preview
            .preview(request.guardrail_definitions, text)
            .await;
        Ok::<_, ManagementFailure<Infallible>>(TestPolicyTemplateResponse {
            overall_action: overall_action(&results),
            results,
        })
    })
    .await;
    answer.map(Json).into_response()
}
