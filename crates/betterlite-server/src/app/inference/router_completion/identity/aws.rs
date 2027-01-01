use betterlite_bedrock::aws_endpoints::live_reads::AttemptKeys;
use betterlite_bedrock::aws_settings::AUTHENTICATION_PARAMS;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::model_group_info::fields::text_list;
use secrecy::SecretString;

use crate::routes::chat::streaming::ChatCalls;

const DROP_LIST: &str = "additional_drop_params";

// router.py lets the kwargs' list replace the row's, and an empty list drops nothing
pub(super) fn attempt_keys(request: &JsonObject, row: &ChatDeployment) -> AttemptKeys {
    let dropped = match request.get(DROP_LIST) {
        None | Some(Json::Null) => row.drop_policy.additional_drop_params.clone(),
        // the provider's parameter policy rejects a malformed list before anything signs
        Some(list) => text_list(list, DROP_LIST).unwrap_or_default(),
    };
    let secret = |field: &str| {
        let kept = !dropped.iter().any(|name| name == field);
        text(request, field)
            .filter(|_| kept)
            .map(SecretString::from)
    };
    AttemptKeys {
        access_key_id: secret("aws_access_key_id"),
        secret_access_key: secret("aws_secret_access_key"),
        session_token: secret("aws_session_token"),
    }
}

// A row outside the startup runtime has no loaded AWS settings, so its merged values go on to the provider.
pub(in crate::app::inference::router_completion) fn strip_loaded_auth(
    calls: &ChatCalls,
    startup: Option<usize>,
    request: &mut JsonObject,
) {
    if calls.attempt.bedrock.is_none() {
        return;
    }
    let loaded = startup.is_some() && calls.owns_bedrock;
    request.retain(|name, _| {
        let field = name.as_str();
        // B303 refuses endpoints in a request, so a live row sends only its credentials and region
        let endpoint = matches!(field, "aws_bedrock_runtime_endpoint" | "aws_sts_endpoint");
        !AUTHENTICATION_PARAMS.contains(&field) || (!loaded && !endpoint)
    });
}
