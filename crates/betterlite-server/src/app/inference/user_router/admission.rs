use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogStore;
use betterlite_router::catalog_updates::admission::admit_provider;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use indexmap::IndexMap;
use serde::Serialize;

use super::error::UserRouterError;
use super::keys::{REDIS_ARGUMENTS, ROUTER_ARGUMENTS};
use crate::health_access_and_connections::credential_scope::reject_os_environ_references;

// the kept arguments as one config document: model_list where config.yaml has it, the rest as its router_settings
#[derive(Serialize)]
struct UserDocument {
    #[serde(skip_serializing_if = "Option::is_none")]
    model_list: Option<Json>,
    router_settings: IndexMap<String, Json>,
}

pub(super) fn load_config(
    environment: &BTreeMap<String, String>,
    user_config: Json,
    construction: RouterConstruction,
    model_cost: &CatalogStore,
) -> Result<(Config, Option<Config>, bool, RouterConstruction), UserRouterError> {
    let (mut document, cache_responses) = load_document(user_config)?;
    let declared = parse_config(environment, &document)?;
    let snapshot = model_cost.load();
    let (admitted, carried) =
        admitted_deployments(&declared, construction, snapshot.catalog.as_ref())?;
    if !admitted.iter().any(|keep| !*keep) {
        return Ok((declared, None, cache_responses, carried));
    }
    retain_admitted_rows(&mut document, &admitted);
    let config = parse_config(environment, &document)?;
    Ok((config, Some(declared), cache_responses, carried))
}

// the router and its admission read the same rows, with custom_llm_provider restored and the deployment limit defaults applied
pub(super) fn router_parts(
    config: &Config,
    cache_enabled: bool,
    construction: RouterConstruction,
) -> RouterParts {
    let mut parts = RouterParts::from_config(config, cache_enabled, construction);
    restore_declared_providers(&mut parts, config);
    apply_limit_defaults(&mut parts, config);
    parts
}

fn admitted_deployments(
    config: &Config,
    construction: RouterConstruction,
    catalog: &ModelCatalog,
) -> Result<(Vec<bool>, RouterConstruction), UserRouterError> {
    let ignore = config
        .sections
        .deployment_identity
        .ignore_invalid_deployments;
    let mut parts = router_parts(config, false, construction);
    let known_model_names: BTreeSet<String> = parts
        .entries
        .iter()
        .map(|entry| entry.model_name.clone())
        .collect();
    let custom_providers: BTreeSet<String> = BTreeSet::new();
    let resolution = ResolutionContext {
        catalog,
        known_model_names: &known_model_names,
        custom_providers: &custom_providers,
        environment: &parts.construction.variables,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let mut admitted = Vec::with_capacity(parts.entries.len());
    for entry in parts.entries.drain(..) {
        match admit_entry(entry, &resolution) {
            Ok(()) => admitted.push(true),
            Err(_error) if ignore => admitted.push(false),
            Err(error) => return Err(UserRouterError::Admission(error)),
        }
    }
    Ok((admitted, parts.construction))
}

fn admit_entry(
    entry: ModelEntry,
    resolution: &ResolutionContext<'_>,
) -> Result<(), InvalidDeployment> {
    // admission reads the model, provider and base only, so its placeholder id never reaches the catalog
    let spec = DeploymentSpec::new(
        entry.model_name,
        entry.litellm_params,
        entry.model_info,
        entry.extra,
        String::new,
    )?;
    admit_provider(&spec, resolution)
}

fn retain_admitted_rows(document: &mut UserDocument, admitted: &[bool]) {
    let Some(Json::List(rows)) = &mut document.model_list else {
        return;
    };
    let mut kept = admitted.iter();
    rows.retain(|_| matches!(kept.next(), Some(&true)));
}

fn restore_declared_providers(parts: &mut RouterParts, config: &Config) {
    // RouterParts::from_config drops custom_llm_provider, which its own provider section keeps by model_list position
    let declared = &config.sections.provider_resolution.deployments;
    for (entry, declared_provider) in parts.entries.iter_mut().zip(declared) {
        if let Some(provider) = declared_provider {
            entry.litellm_params.insert(
                "custom_llm_provider".to_owned(),
                Json::Text(provider.clone()),
            );
        }
    }
}

fn apply_limit_defaults(parts: &mut RouterParts, config: &Config) {
    let limits = &config.sections.auth_limit_inputs.deployments;
    for (entry, defaults) in parts.entries.iter_mut().zip(limits) {
        let limited = [
            (
                "default_api_key_rpm_limit",
                &defaults.default_api_key_rpm_limit,
            ),
            (
                "default_api_key_tpm_limit",
                &defaults.default_api_key_tpm_limit,
            ),
        ];
        for (key, limit) in limited {
            if let Some(value) = limit {
                entry.litellm_params.insert(key.to_owned(), value.clone());
            }
        }
    }
}

fn parse_config(
    environment: &BTreeMap<String, String>,
    document: &UserDocument,
) -> Result<Config, UserRouterError> {
    let source = serde_json::to_string(document).map_err(UserRouterError::Encode)?;
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    loader
        .load(&source)
        .map_err(|error| UserRouterError::Load(Box::new(error)))
}

// get_valid_args' filter, then the refusals a request-supplied Router argument earns before anything reads it
fn load_document(user_config: Json) -> Result<(UserDocument, bool), UserRouterError> {
    let Json::Object(fields) = user_config else {
        return Err(UserRouterError::NotObject);
    };
    let mut kept: IndexMap<String, Json> = fields
        .into_iter()
        .filter(|(key, _value)| ROUTER_ARGUMENTS.contains(&key.as_str()))
        .collect();
    // the loader resolves os.environ/ values, so the scan runs before it reads anything
    reject_os_environ_references(&kept)?;
    let redis = REDIS_ARGUMENTS
        .into_iter()
        .find(|key| kept.get(*key).is_some_and(|value| *value != Json::Null));
    if let Some(key) = redis {
        return Err(UserRouterError::Redis { key });
    }
    // a null Redis argument is its default, and routing_state_store would read a kept one as the router's Redis
    for key in REDIS_ARGUMENTS {
        kept.shift_remove(key);
    }
    let cache_responses = cache_flag(kept.shift_remove("cache_responses").as_ref())?;
    let document = UserDocument {
        model_list: kept.shift_remove("model_list"),
        router_settings: kept,
    };
    Ok((document, cache_responses))
}

// absent or null is Router.__init__'s False; any other type names the field, as docs/compatibility.md says
const fn cache_flag(value: Option<&Json>) -> Result<bool, UserRouterError> {
    match value {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(flag)) => Ok(*flag),
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(UserRouterError::CacheResponses)
        }
    }
}
