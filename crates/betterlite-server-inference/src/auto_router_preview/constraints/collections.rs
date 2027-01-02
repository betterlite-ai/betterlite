use super::super::text;
use super::{Collector, Json, JsonObject, Kind, LocPart, Model, Rule, values};
use betterlite_router::complexity_scoring::tier::ComplexityTier;
use betterlite_router::custom_dimensions::MAX_CUSTOM_DIMENSIONS;
use betterlite_server_management::member_router_writes::body::object;
use std::{collections::BTreeSet, ops::Bound::Unbounded, slice};

pub(super) fn sequence(
    collector: &mut Collector,
    rule: Rule,
    parent: Model,
    value: &Json,
) -> Option<Kind> {
    let Json::List(items) = value else {
        return Some(if matches!(rule, Rule::List | Rule::Rows(Model::Keyword)) {
            Kind::List
        } else {
            Kind::Tuple
        });
    };
    let before = (collector.count, collector.bytes);
    let mut valid = 0_usize;
    for (index, item) in items.iter().enumerate() {
        let start = collector.count;
        collector.path.push(LocPart::Index(index));
        if let Rule::Rows(nested) = rule {
            collector.model(nested, item);
        } else {
            let issue = match text(Some(item)) {
                Some(word) if matches!(rule, Rule::Matchers) => values::length(word, 256),
                Some(_) => None,
                None => Some(Kind::Text),
            };
            collector.record(issue);
        }
        let _index = collector.path.pop();
        valid = valid.saturating_add(usize::from(start == collector.count));
        if (matches!(rule, Rule::Rows(Model::Dimension)) && valid > MAX_CUSTOM_DIMENSIONS)
            || (matches!(rule, Rule::Matchers) && valid > 32)
        {
            (collector.count, collector.bytes) = before;
            collector.issues.truncate(collector.count);
            return Some(Kind::Excess);
        }
    }
    let empty = matches!(parent, Model::Keyword) && items.is_empty();
    (empty || matches!(rule, Rule::Rows(Model::Marker)) && valid == 0).then_some(Kind::Empty)
}

pub(super) fn mapping(collector: &mut Collector, key: &str, value: &Json) -> Option<Kind> {
    let Json::Object(map) = value else {
        return Some(Kind::Mapping);
    };
    for (name, entry) in map {
        collector.path.push(LocPart::Field(name.clone()));
        let issue = match key {
            "tiers" | "litellm_params" => None,
            "tier_model_configs" => {
                sequence(collector, Rule::Rows(Model::Entry), Model::Router, entry)
            }
            "tier_labels" => label(collector, name, entry),
            "token_thresholds" => values::numeric(entry, Kind::Integer, Unbounded, Unbounded),
            _ => (!matches!(entry, Json::Number(_))).then_some(Kind::Float),
        };
        collector.record(issue);
        let _key = collector.path.pop();
    }
    None
}

fn label(collector: &mut Collector, name: &str, entry: &Json) -> Option<Kind> {
    if ComplexityTier::built_in(name).is_none() {
        collector.field("[key]", Kind::Choice);
    }
    (!matches!(entry, Json::Text(_))).then_some(Kind::Text)
}

// Tier entries are normalized before field validation. The first bad entry stops that pass.
pub(super) fn tiers(collector: &mut Collector, row: &JsonObject) {
    let Some(Json::Object(tiers)) = row.get("tiers") else {
        return;
    };
    let overrides = object(row.get("tier_model_configs"))
        .into_iter()
        .flat_map(JsonObject::values);
    for (pool, primary) in tiers
        .values()
        .map(|pool| (pool, true))
        .chain(overrides.map(|pool| (pool, false)))
    {
        let entries = if let Json::List(items) = pool {
            items.as_slice()
        } else {
            slice::from_ref(pool)
        };
        let mut names = BTreeSet::new();
        for entry in entries {
            if primary && let Json::Text(name) = entry {
                names.insert(name.as_str());
                continue;
            }
            collector.model(Model::Entry, entry);
            if collector.count != 0 {
                return;
            }
            if let Some(name) = object(Some(entry)).and_then(|item| text(item.get("model_name"))) {
                names.insert(name);
            }
        }
        if primary && names.len() != entries.len() {
            collector.record(Some(Kind::Value));
            return;
        }
    }
}
