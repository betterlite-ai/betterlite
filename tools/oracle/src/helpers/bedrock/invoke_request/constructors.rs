use betterlite_bedrock::invoke_request::defaults::CohereDefaults;
use betterlite_bedrock::legacy_models::family::{ClassAttribute, ClassAttributes};
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use serde_json::{Value, json};

use super::failure;
use super::input::{AttributeEntry, Constructors};

pub(super) fn constructors_case(case: &Constructors) -> HelperResult {
    let seeded = seeded_attributes(&case.attributes)?;
    let mut rows = Vec::with_capacity(case.rows.len());
    for row in &case.rows {
        let mut record = CohereDefaults {
            attributes: seeded.clone(),
        };
        let initial = project(&record)?;
        let mut after = Vec::with_capacity(row.calls.len());
        for values in &row.calls {
            record.update(values).map_err(failure)?;
            after.push(project(&record)?);
        }
        rows.push(json!({"initial": initial, "after": after}));
    }
    Ok(json!({"rows": rows}))
}

// The class dictionary a fresh Python fixture class carries, then the case's own values.
fn seeded_attributes(entries: &[AttributeEntry]) -> Result<ClassAttributes, Box<HelperError>> {
    let mut attributes: ClassAttributes = serde_json::from_value(json!({
        "__dunder__": "hidden",
        "function": {"kind": "function"},
        "builtin": {"kind": "builtin"},
        "none": null,
        "descriptor": {"kind": "descriptor"},
        "_abc_impl": {"kind": "abc_data"},
    }))
    .map_err(failure)?;
    for entry in entries {
        let value = entry.value.clone().unwrap_or(Json::Null);
        attributes.insert(entry.name.clone(), ClassAttribute::Value(value));
    }
    Ok(attributes)
}

fn project(defaults: &CohereDefaults) -> Result<Value, Box<HelperError>> {
    serde_json::to_value(defaults.get_config()).map_err(failure)
}
