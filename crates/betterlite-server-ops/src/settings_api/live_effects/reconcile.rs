use std::collections::BTreeMap;

use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{DbRow, JsonValue, Section};
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

const PERSISTED_SECTIONS: [Section; 3] = [
    Section::GeneralSettings,
    Section::RouterSettings,
    Section::LitellmSettings,
];

pub(super) type StoredRows = BTreeMap<&'static str, BTreeMap<String, JsonValue>>;

fn merge_snapshot_section(
    current: &mut JsonValue,
    previous: Option<&JsonValue>,
    saved: &JsonValue,
) {
    let (Some(current_section), Some(saved_section)) = (current.as_object_mut(), saved.as_object())
    else {
        return;
    };
    let before_object = previous.and_then(JsonValue::as_object);
    for (setting, value) in saved_section {
        let before_value = before_object.and_then(|entries| entries.get(setting));
        if before_value == Some(value) {
            continue;
        }
        if current_section.get(setting) == before_value {
            current_section.insert(setting.clone(), value.clone());
        }
    }
    let Some(before_section) = before_object else {
        return;
    };
    for setting in before_section.keys() {
        if !saved_section.contains_key(setting)
            && current_section.get(setting) == before_section.get(setting)
        {
            current_section.remove(setting);
        }
    }
}

fn merge_saved_object(
    current: &mut BTreeMap<String, JsonValue>,
    key: &str,
    previous: Option<&JsonValue>,
    saved: &JsonValue,
) {
    let JsonValue::Object(_) = saved else {
        return;
    };
    if previous.is_some_and(|value| !value.is_object()) {
        return;
    }
    match current.get_mut(key) {
        Some(current_value) => merge_snapshot_section(current_value, previous, saved),
        None if previous.is_none() => {
            current.insert(key.to_owned(), saved.clone());
        }
        None => {}
    }
}

// merge each saved setting into the current section, so a concurrent edit to another setting in the same section lands
fn apply_saved_snapshot(
    current: &mut BTreeMap<String, JsonValue>,
    before: &BTreeMap<String, JsonValue>,
    saved: &BTreeMap<String, JsonValue>,
) {
    for (key, value) in saved {
        merge_saved_object(current, key, before.get(key), value);
    }
    for (key, previous) in before {
        if current.get(key) != Some(previous) {
            continue;
        }
        if let Some(value) = saved.get(key) {
            current.insert(key.clone(), value.clone());
        } else {
            current.remove(key);
        }
    }
    for (key, value) in saved {
        if !before.contains_key(key) {
            current.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

fn stored_section(state: &ProxyConfigState, section: Section) -> BTreeMap<String, JsonValue> {
    let Some(store) = state.settings_store(section) else {
        return BTreeMap::new();
    };
    store
        .iter()
        .filter_map(|(key, _value)| match store.resolution(key) {
            Resolution::Db(value) => Some((key.to_owned(), value.clone())),
            Resolution::Config(_) | Resolution::Unset => None,
        })
        .collect()
}

pub(super) fn stored_rows(state: &ProxyConfigState) -> StoredRows {
    PERSISTED_SECTIONS
        .map(|section| (section.name(), stored_section(state, section)))
        .into_iter()
        .collect()
}

fn reconcile_row(
    mut current: BTreeMap<String, JsonValue>,
    before: Option<&BTreeMap<String, JsonValue>>,
    written: &BTreeMap<String, JsonValue>,
) -> BTreeMap<String, JsonValue> {
    for (key, value) in written {
        let previous = before.and_then(|row| row.get(key));
        if current.get(key) == previous {
            current.insert(key.clone(), value.clone());
        }
    }
    if let Some(before_row) = before {
        for key in before_row.keys() {
            if !written.contains_key(key) && current.get(key) == before_row.get(key) {
                current.remove(key);
            }
        }
    }
    current
}

pub(super) fn replay_persisted(
    state: &mut ProxyConfigState,
    before_rows: &StoredRows,
    persisted: Vec<(Section, BTreeMap<String, JsonValue>)>,
    before_snapshot: &BTreeMap<String, JsonValue>,
    saved_snapshot: &BTreeMap<String, JsonValue>,
) {
    for (section, written) in persisted {
        let current = stored_section(state, section);
        let before = before_rows.get(section.name());
        let merged = reconcile_row(current, before, &written);
        state.apply_section_row(section, DbRow::from(section), merged);
    }
    apply_saved_snapshot(&mut state.snapshot, before_snapshot, saved_snapshot);
}
