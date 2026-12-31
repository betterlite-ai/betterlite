use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::Error;
use serde_with::{DefaultOnNull, OneOrMany, serde_as};
use std::collections::{BTreeMap, VecDeque};
use std::slice::from_mut;

type Names = IndexMap<String, IgnoredAny>;

#[derive(Deserialize)]
struct Scope {
    #[serde(default)]
    custom_llm_provider: String,
    extra_headers: Option<Names>,
}

#[serde_as]
#[derive(Default, Deserialize)]
struct HeaderOrder {
    headers: Option<Names>,
    extra_headers: Option<Names>,
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull<OneOrMany<_>>")]
    provider_specific_header: Vec<Scope>,
}

#[derive(Serialize)]
struct OrderedInput {
    #[serde(flatten)]
    fields: JsonMap,
    #[serde(flatten)]
    ordered: IndexMap<&'static str, Json>,
}

// Only names come from the original body. A hook can edit, add or delete the values.
pub(super) fn encode_fields(body: &[u8], mut fields: JsonMap) -> Result<Vec<u8>, Error> {
    let order = serde_json::from_slice::<HeaderOrder>(body).unwrap_or_default();
    let mut ordered = IndexMap::new();
    for (name, names) in [
        ("headers", order.headers),
        ("extra_headers", order.extra_headers),
    ] {
        if let Some(value) = fields.remove(name) {
            let mut edited = serde_json::from_value(value)?;
            restore_order(&mut edited, names.as_ref());
            ordered.insert(name, edited);
        }
    }
    let key = "provider_specific_header";
    if let Some(raw) = fields.remove(key) {
        let mut scopes = serde_json::from_value(raw)?;
        let entries = if let Json::List(items) = &mut scopes {
            items.as_mut_slice()
        } else {
            from_mut(&mut scopes)
        };
        restore_scopes(entries, order.provider_specific_header);
        ordered.insert(key, scopes);
    }
    serde_json::to_vec(&OrderedInput { fields, ordered })
}

fn restore_scopes(entries: &mut [Json], originals: Vec<Scope>) {
    let mut by_provider = BTreeMap::new();
    for scope in originals {
        let queue = by_provider
            .entry(scope.custom_llm_provider)
            .or_insert_with(VecDeque::new);
        queue.push_back(scope.extra_headers);
    }
    for entry in entries {
        if let Json::Object(map) = entry
            && let Some(Json::Text(provider)) = map.get("custom_llm_provider")
            && let Some(scopes) = by_provider.get_mut(provider)
            && let Some(names) = scopes.pop_front()
            && let Some(headers) = map.get_mut("extra_headers")
        {
            restore_order(headers, names.as_ref());
        }
    }
}

fn restore_order(value: &mut Json, names: Option<&Names>) {
    if let Json::Object(entries) = value
        && let Some(original) = names
    {
        entries.sort_by_cached_key(|key, _| original.get_index_of(key).unwrap_or(usize::MAX));
    }
}
