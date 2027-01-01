use std::sync::PoisonError;

use betterlite_core::api::managed_resource_ids::decode_unified_id;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use opentelemetry::Context;
use secrecy::SecretString;

use super::FileRoute;
use super::arguments::bad_request;
use super::catalog::{ModelHint, Resolution, SELECTION};
use crate::api::vector_file_resolution::StoreDeps;
use crate::api::vector_file_resolution::store_overlay::apply_store_overlay;

// Use the path ID checked by the route, before a unified ID becomes its provider ID.
fn overlay(scope: &Resolution, args: &RequestMap) -> Result<RequestMap, GenericError> {
    let id = scope.store_id.as_str();
    let stores = &scope.state.shared.vector_stores.stores;
    let live = stores.read().unwrap_or_else(PoisonError::into_inner);
    let store = live.as_ref().and_then(|registry| registry.store_by_id(id));
    let deps = StoreDeps {
        managed_store: store,
        registry: None,
        should_lookup_registry: false,
    };
    let mut fields = RequestMap::new();
    apply_store_overlay(&mut fields, id, &deps).map_err(|error| plain_error(&error.to_string()))?;
    let entries = &scope.state.config.sections.vector_store_registry.stores;
    if store.is_none()
        && decode_unified_id(id).is_none()
        && let Some(params) = entries
            .iter()
            .filter_map(|entry| entry.litellm_params.as_ref())
            .find(|params| text(params, "vector_store_id") == Some(id))
    {
        fields.clone_from(params);
    }
    let expected = text(&fields, "vector_store_id").unwrap_or(id);
    if text(args, "vector_store_id") != Some(expected) {
        return Err(bad_request("invalid resolved vector_store_id".to_owned()));
    }
    Ok(fields)
}

// The api_base the operator set with the --api_base flag, which the pre-call step copies into every request's data
pub(crate) struct TrustedApiBase(pub(crate) String);

// The model the pre-call step left in the data after its default and alias rewrites, when an operator default set it
pub(crate) struct TrustedModel(pub(crate) String);

// What the pre-call step wrote into the request from the operator's settings: the --api_base flag's value and the default model
struct Preset<'value> {
    api_base: Option<&'value str>,
    model: Option<&'value str>,
}

// The applied model hint, checked against the store overlay and the request's own fields
fn selected_hint(
    op: FileRoute,
    args: &RequestMap,
    applied: Option<ModelHint>,
    store: &RequestMap,
    preset: &Preset<'_>,
) -> Result<ModelHint, GenericError> {
    let invalid = || bad_request("invalid resolved vector file credentials".to_owned());
    let mut hint = applied.ok_or_else(invalid)?;
    // List resolves its hint after the store overlay. Other routes apply the store last.
    if op != FileRoute::List && store.contains_key("extra_headers") {
        hint.headers = None;
    }
    let target = text(store, "model").filter(|_| op != FileRoute::List);
    if let Some(model) = target {
        model.clone_into(&mut hint.target);
        hint.concrete_model = None;
    }
    hint.base = text(store, "api_base").map(str::to_owned).or(hint.base);
    // the CLI override applies after the credentials resolve
    if let Some(flag) = preset.api_base {
        hint.base = Some(flag.to_owned());
    }
    let key = text(store, "api_key").map(SecretString::from);
    let model = text(args, "model");
    let hinted = target.or(hint.concrete_model.as_deref());
    // the pre-call step overwrites the model with the default, so the hint's concrete model never reaches its output
    if (model != hinted && (model.is_none() || model != preset.model))
        || text(args, "api_base") != hint.base.as_deref()
        || (key.is_none() && args.contains_key("api_key"))
    {
        return Err(invalid());
    }
    // the configured default is the routing target, and the hint keeps its credentials and destination
    let replacing = model.filter(|name| preset.model == Some(*name) && hinted != Some(*name));
    if let Some(default) = replacing {
        default.clone_into(&mut hint.target);
        hint.concrete_model = None;
    }
    hint.key = key.or(hint.key);
    Ok(hint)
}

pub(crate) fn resolve(op: FileRoute, args: &RequestMap) -> Result<Option<ModelHint>, GenericError> {
    if args.contains_key("base_url") {
        return Err(bad_request("the request cannot set base_url".to_owned()));
    }
    let context = Context::current();
    let resolution = context.get::<Resolution>();
    let store = resolution
        .map(|scope| overlay(scope, args))
        .transpose()?
        .unwrap_or_default();
    let base = text(&store, "api_base");
    // the flag's value, when the request's api_base is the one the pre-call step copied from it
    let flagged = context
        .get::<TrustedApiBase>()
        .map(|flag| flag.0.as_str())
        .filter(|flag| text(args, "api_base") == Some(*flag));
    if let Some(token) = text(args, SELECTION) {
        let scope = resolution.and_then(|found| found.take_applied(token));
        let preset = Preset {
            api_base: flagged,
            model: context.get::<TrustedModel>().map(|model| model.0.as_str()),
        };
        return selected_hint(op, args, scope, &store, &preset).map(Some);
    }
    if args.contains_key("api_base")
        && flagged.is_none()
        && (base.is_none() || base != text(args, "api_base"))
    {
        return Err(bad_request("the request cannot set api_base".to_owned()));
    }
    Ok(None)
}
