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

fn apply_snapshot_value(
    current: &mut BTreeMap<String, JsonValue>,
    key: String,
    before: Option<&JsonValue>,
    saved: JsonValue,
) {
    let JsonValue::Object(saved_section) = saved else {
        current.insert(key, saved);
        return;
    };
    let Some(JsonValue::Object(current_section)) = current.get_mut(&key) else {
        current.insert(key, JsonValue::Object(saved_section));
        return;
    };
    let Some(original) = before else {
        current_section.extend(saved_section);
        return;
    };
    let JsonValue::Object(before_section) = original else {
        *current_section = saved_section;
        return;
    };
    for setting in before_section.keys() {
        if !saved_section.contains_key(setting) {
            current_section.remove(setting);
        }
    }
    for (setting, value) in saved_section {
        if before_section.get(&setting) != Some(&value) {
            current_section.insert(setting, value);
        }
    }
}

// apply each setting the request changed against its baseline, leaving concurrent edits to other settings alone
pub(super) fn apply_saved_snapshot(
    current: &mut BTreeMap<String, JsonValue>,
    before: &BTreeMap<String, JsonValue>,
    saved: BTreeMap<String, JsonValue>,
) {
    for key in before.keys() {
        if !saved.contains_key(key) {
            current.remove(key);
        }
    }
    for (key, saved_value) in saved {
        let before_value = before.get(&key);
        if before_value != Some(&saved_value) {
            apply_snapshot_value(current, key, before_value, saved_value);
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
    written: BTreeMap<String, JsonValue>,
) -> BTreeMap<String, JsonValue> {
    if let Some(before_row) = before {
        for key in before_row.keys() {
            if !written.contains_key(key) {
                current.remove(key);
            }
        }
    }
    for (key, value) in written {
        let previous = before.and_then(|row| row.get(&key));
        if previous != Some(&value) {
            current.insert(key, value);
        }
    }
    current
}

pub(super) fn replay_persisted(
    state: &mut ProxyConfigState,
    before_rows: &StoredRows,
    persisted: Vec<(Section, BTreeMap<String, JsonValue>)>,
    before_snapshot: &BTreeMap<String, JsonValue>,
    saved_snapshot: BTreeMap<String, JsonValue>,
) {
    for (section, written) in persisted {
        let current = stored_section(state, section);
        let before = before_rows.get(section.name());
        let merged = reconcile_row(current, before, written);
        state.apply_section_row(section, DbRow::from(section), merged);
    }
    apply_saved_snapshot(&mut state.snapshot, before_snapshot, saved_snapshot);
}
