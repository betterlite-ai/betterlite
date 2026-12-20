use super::{MemberPath, attribute_text, decode_scim_member_path, parse_member_entries};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_server_management::scim_access_reconciliation::active::SCIM_ACTIVE_METADATA_KEY;
use betterlite_server_management::scim_member_identity::member_value::json_object_fields;
use betterlite_server_management::scim_projections::truthiness::is_set;
use betterlite_server_management::scim_records::attribute::DirectoryAttribute;
use betterlite_server_management::scim_records::patch::{Patch, PatchOp, PatchOperation};
use betterlite_server_management::scim_records::{ENTITLEMENTS_METADATA_KEY, ROLES_METADATA_KEY};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};

const NAMES: &str = "scim_metadata";

#[derive(Debug, thiserror::Error)]
pub enum PatchError {
    #[error("patch the whole {0} attribute")]
    Partial(String),
    #[error("the {0} attribute requires a value")]
    Missing(String),
    #[error("expected a string or directory attribute")]
    Shape,
    #[error("invalid SCIM patch value")]
    Value(#[from] serde_json::Error),
    #[error("stored SCIM names must be an object")]
    Names,
}

// Missing columns stay untouched, while remove explicitly writes a SQL NULL.
#[derive(Debug, Serialize)]
pub struct Column(pub Option<String>);

#[derive(Debug, Serialize)]
pub struct Changes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_alias: Option<Column>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sso_user_id: Option<Column>,
    pub metadata: Payload,
    pub teams: Vec<String>,
}

struct Working {
    alias: Option<Column>,
    external: Option<Column>,
    metadata: Payload,
    names: JsonData,
    teams: BTreeSet<String>,
    replacement: Option<BTreeSet<String>>,
}

pub fn apply_patch(
    mut metadata: Payload,
    teams: &[String],
    patch: &Patch,
) -> Result<Changes, PatchError> {
    let names = metadata
        .0
        .remove(NAMES)
        .unwrap_or_else(|| JsonData::Object(BTreeMap::new()));
    let mut working = Working {
        alias: None,
        external: None,
        metadata,
        names,
        teams: teams.iter().cloned().collect(),
        replacement: None,
    };
    for operation in &patch.operations {
        working.apply(operation)?;
    }
    working.metadata.0.insert(NAMES.to_owned(), working.names);
    Ok(Changes {
        user_alias: working.alias,
        sso_user_id: working.external,
        metadata: working.metadata,
        teams: working
            .replacement
            .unwrap_or(working.teams)
            .into_iter()
            .collect(),
    })
}

fn active_value(value: &JsonData) -> bool {
    if let JsonData::String(text) = value {
        text.to_lowercase().parse::<bool>().unwrap_or_default()
    } else {
        is_set(value)
    }
}

impl Working {
    fn apply(&mut self, operation: &PatchOperation) -> Result<(), PatchError> {
        let path = operation.path.as_deref().unwrap_or_default();
        let lower = path.to_lowercase();
        let raw = operation.value.as_deref().map_or("null", RawValue::get);
        if path.is_empty() && raw.trim_start().starts_with('{') {
            return pathless(self, operation.op, raw);
        }
        let value: JsonData = serde_json::from_str(raw)?;
        let base = lower.split(['[', '.']).next().unwrap_or_default();
        let op = operation.op;
        match base {
            "entitlements" | "roles" if lower != base => Err(PatchError::Partial(base.to_owned())),
            _ if lower.starts_with("groups") => {
                update_groups(&mut self.teams, &mut self.replacement, op, path, &value)
            }
            _ => self.field(&lower, op, value),
        }
    }

    fn nested_names(&mut self, op: PatchOp, raw: &str) -> Result<(), PatchError> {
        for (path, value) in name_fields(raw)? {
            self.field(&path, op, value)?;
        }
        Ok(())
    }

    fn field(&mut self, path: &str, op: PatchOp, value: JsonData) -> Result<(), PatchError> {
        let remove = op == PatchOp::Remove;
        match path {
            "displayname" | "externalid" => {
                let text = if remove {
                    None
                } else {
                    Some(attribute_text(&value)?)
                };
                let column = if path == "displayname" {
                    &mut self.alias
                } else {
                    &mut self.external
                };
                *column = Some(Column(text));
            }
            "name.givenname" | "name.familyname" => {
                update_name(&mut self.names, path, remove, &value)?;
            }
            "entitlements" | "roles" => {
                update_directory(&mut self.metadata, path, op, value)?;
            }
            "active" if remove => {
                self.metadata.0.remove(SCIM_ACTIVE_METADATA_KEY);
            }
            "active" => {
                let active = active_value(&value);
                self.metadata
                    .0
                    .insert(SCIM_ACTIVE_METADATA_KEY.to_owned(), JsonData::Bool(active));
            }
            _ if remove => {
                self.metadata.0.remove(path);
            }
            _ => {
                self.metadata.0.insert(path.to_owned(), value);
            }
        }
        Ok(())
    }
}

enum PathlessField {
    Attribute { path: String, value: JsonData },
    Name(String),
}

fn pathless(working: &mut Working, op: PatchOp, raw: &str) -> Result<(), PatchError> {
    for field in pathless_fields(raw)? {
        match field {
            PathlessField::Attribute { path, value } => working.field(&path, op, value)?,
            PathlessField::Name(raw) => working.nested_names(op, &raw)?,
        }
    }
    Ok(())
}

fn pathless_fields(raw: &str) -> Result<Vec<PathlessField>, serde_json::Error> {
    let fields: IndexMap<String, Box<RawValue>> = serde_json::from_str(raw)?;
    let mut selected = Vec::new();
    for (key, entry) in fields {
        let lower = key.to_lowercase();
        match lower.as_str() {
            "active" | "displayname" | "externalid" | "roles" | "entitlements" => {
                selected.push(PathlessField::Attribute {
                    path: lower,
                    value: serde_json::from_str(entry.get())?,
                });
            }
            "name" if entry.get().trim_start().starts_with('{') => {
                selected.push(PathlessField::Name(entry.get().to_owned()));
            }
            _ => {}
        }
    }
    Ok(selected)
}

fn update_name(
    stored: &mut JsonData,
    path: &str,
    remove: bool,
    value: &JsonData,
) -> Result<(), PatchError> {
    let JsonData::Object(names) = stored else {
        return Err(PatchError::Names);
    };
    let key = match path {
        "name.givenname" => "givenName",
        "name.familyname" => "familyName",
        _ => return Err(PatchError::Names),
    };
    if remove {
        names.remove(key);
    } else {
        names.insert(key.to_owned(), JsonData::String(attribute_text(value)?));
    }
    Ok(())
}

fn update_directory(
    metadata: &mut Payload,
    path: &str,
    op: PatchOp,
    value: JsonData,
) -> Result<(), PatchError> {
    let key = match path {
        "roles" => ROLES_METADATA_KEY,
        _ => ENTITLEMENTS_METADATA_KEY,
    };
    if op == PatchOp::Remove {
        metadata.0.remove(key);
        return Ok(());
    }
    let entries = match value {
        JsonData::Null => return Err(PatchError::Missing(path.to_owned())),
        JsonData::Array(items) => items,
        single @ (JsonData::String(_) | JsonData::Object(_)) => vec![single],
        JsonData::Bool(_) | JsonData::Number(_) => return Err(PatchError::Shape),
    };
    let mut attributes = Vec::with_capacity(entries.len());
    for entry in entries {
        if !matches!(entry, JsonData::String(_)) && json_object_fields(&entry).is_none() {
            return Err(PatchError::Shape);
        }
        let attribute: DirectoryAttribute = serde_json::from_str(&serde_json::to_string(&entry)?)?;
        let mut fields: Payload = serde_json::from_str(&serde_json::to_string(&attribute)?)?;
        fields.0.retain(|_, item| !matches!(item, JsonData::Null));
        attributes.push(JsonData::Object(fields.0));
    }
    if op == PatchOp::Add
        && let Some(JsonData::Array(existing)) = metadata.0.get_mut(key)
    {
        existing.append(&mut attributes);
    } else {
        metadata
            .0
            .insert(key.to_owned(), JsonData::Array(attributes));
    }
    Ok(())
}

fn update_groups(
    teams: &mut BTreeSet<String>,
    replacement: &mut Option<BTreeSet<String>>,
    op: PatchOp,
    path: &str,
    value: &JsonData,
) -> Result<(), PatchError> {
    let ids = if matches!(value, JsonData::Null) {
        decode_scim_member_path(path.as_bytes(), MemberPath::Groups)
    } else {
        parse_member_entries(value)?
            .into_iter()
            .map(|member| member.value)
            .collect()
    };
    match op {
        PatchOp::Replace => *replacement = Some(ids.into_iter().collect()),
        PatchOp::Add => teams.extend(ids),
        PatchOp::Remove => {
            for id in ids {
                teams.remove(&id);
            }
        }
    }
    Ok(())
}

fn name_fields(raw: &str) -> Result<Vec<(String, JsonData)>, serde_json::Error> {
    let names: IndexMap<String, JsonData> = serde_json::from_str(raw)?;
    Ok(names
        .into_iter()
        .filter_map(|(name, value)| {
            let sub = name.to_lowercase();
            matches!(sub.as_str(), "givenname" | "familyname")
                .then(|| (format!("name.{sub}"), value))
        })
        .collect())
}
