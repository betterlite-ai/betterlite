use betterlite_config::sections::settings::JsonValue;

use crate::api::proxy_endpoint_support::{ModelNameCatalog, is_known_model};

// Router.get_model_names: a lookup failure is a false answer, never an error on this predicate
#[must_use]
// ast-grep-ignore: no-padded-one-line-functions - the model lookup and the catalog predicate are one question at each call
pub fn uses_router_model(body: &JsonValue, router: Option<&dyn ModelNameCatalog>) -> bool {
    let model = body.get("model").and_then(JsonValue::as_str);
    is_known_model(model, router).unwrap_or(false)
}
