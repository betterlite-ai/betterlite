mod tests;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;
use indexmap::IndexMap;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CallerAliases {
    pub own: Vec<IndexMap<String, String>>,
    pub rewrite: Vec<IndexMap<String, String>>,
}

#[must_use]
pub fn alias_map(aliases: &Json) -> IndexMap<String, String> {
    let Json::Object(entries) = aliases else {
        return IndexMap::new();
    };
    entries
        .iter()
        .filter_map(|(alias, raw_target)| {
            let Json::Text(target) = raw_target else {
                return None;
            };
            Some((alias.clone(), target.clone()))
        })
        .collect()
}

#[must_use]
pub fn caller_alias_maps(
    key_aliases: &Json,
    team_aliases: &Json,
    key_team_id: Option<&str>,
    listed_team_id: Option<&str>,
    global_aliases: &BTreeMap<String, String>,
) -> CallerAliases {
    let key_map = alias_map(key_aliases);
    let team_map = alias_map(team_aliases);
    let global_map = global_aliases
        .iter()
        .map(|(alias, target)| (alias.clone(), target.clone()))
        .collect::<IndexMap<_, _>>();
    if listed_team_id.is_some_and(|listed| Some(listed) != key_team_id) {
        return CallerAliases {
            own: vec![key_map.clone()],
            rewrite: vec![key_map.clone(), global_map, key_map],
        };
    }
    CallerAliases {
        own: vec![team_map.clone(), key_map.clone()],
        rewrite: vec![team_map, key_map.clone(), global_map, key_map],
    }
}

fn rewrite(name: &str, maps: &[IndexMap<String, String>]) -> Option<String> {
    let mut target = name.to_owned();
    for aliases in maps {
        if let Some(replacement) = aliases.get(&target) {
            target.clone_from(replacement);
        }
    }
    (target.as_str() != name).then_some(target)
}

#[must_use]
pub fn alias_target(
    model_id: &str,
    aliases: &CallerAliases,
    listed: &BTreeSet<String>,
) -> Option<String> {
    if listed.contains(model_id) {
        return None;
    }
    rewrite(model_id, &aliases.rewrite)
}

#[must_use]
pub fn alias_listing_entries(
    entries: &[(String, String)],
    aliases: &CallerAliases,
) -> Vec<(String, String)> {
    let lookup = entries.iter().cloned().collect::<BTreeMap<_, _>>();
    let lookup_ids = lookup.values().cloned().collect::<BTreeSet<_>>();
    let mut result = entries.to_vec();
    let mut seen_aliases = BTreeSet::new();
    for map in &aliases.own {
        for alias in map.keys() {
            if lookup.contains_key(alias) || !seen_aliases.insert(alias.clone()) {
                continue;
            }
            let Some(target) = rewrite(alias, &aliases.rewrite) else {
                continue;
            };
            let lookup_id = match lookup.get(&target) {
                Some(found) => found.clone(),
                None if lookup_ids.contains(&target) => target,
                None => continue,
            };
            result.push((alias.clone(), lookup_id));
        }
    }
    result
}
