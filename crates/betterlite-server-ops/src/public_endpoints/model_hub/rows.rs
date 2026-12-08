use std::collections::BTreeMap;

use betterlite_server_management::list_api::memory::Cell;
use betterlite_server_management::list_api::memory::Cells;
use betterlite_server_management::model_management::group_info::ModelGroupInfoProxy;

use super::error::ModelHubError;
use super::ports::ModelGroupCatalog;

// _get_model_group_info: first occurrence order, a metadata record when the router has one, the
// class defaults otherwise, and is_public_model_group marked on the row's own model_group.
pub(crate) fn published_rows(
    catalog: Option<&dyn ModelGroupCatalog>,
    public_groups: Option<&[String]>,
) -> Result<Vec<ModelGroupInfoProxy>, ModelHubError> {
    let Some(catalog) = catalog else {
        return Err(ModelHubError::NoRouter);
    };
    let Some(names) = public_groups else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    for name in unique_names(names) {
        let info = catalog.model_group_info(name)?;
        let effective = info
            .as_ref()
            .map_or(name, |found| found.model_group.as_str());
        let marked = names.iter().any(|group| group == effective);
        rows.push(ModelGroupInfoProxy::row(info.as_ref(), name, marked));
    }
    Ok(rows)
}

// The page's executor rows: one cell record per published row, built once for every read they feed.
#[must_use]
pub(crate) fn cell_rows(rows: Vec<ModelGroupInfoProxy>) -> Vec<(ModelGroupInfoProxy, Cells)> {
    rows.into_iter()
        .map(|row| {
            let row_cells = cells(&row);
            (row, row_cells)
        })
        .collect()
}

// _cells: the fields the list sorts and filters on, providers and features as repeated values.
#[must_use]
pub(crate) fn cells(row: &ModelGroupInfoProxy) -> Cells {
    let mut cells = BTreeMap::new();
    cells.insert(
        String::from("model_group"),
        Cell::Text(row.model_group.clone()),
    );
    cells.insert(String::from("mode"), optional_text(row.mode.as_deref()));
    cells.insert(
        String::from("providers"),
        Cell::Repeated(text_cells(&row.providers)),
    );
    cells.insert(String::from("features"), Cell::Repeated(feature_cells(row)));
    for (field, amount) in [
        ("max_input_tokens", row.max_input_tokens),
        ("max_output_tokens", row.max_output_tokens),
        ("input_cost_per_token", row.input_cost_per_token),
        ("output_cost_per_token", row.output_cost_per_token),
    ] {
        cells.insert(field.to_owned(), amount.map_or(Cell::Null, Cell::Money));
    }
    for (field, amount) in [("rpm", row.rpm), ("tpm", row.tpm)] {
        cells.insert(field.to_owned(), amount.map_or(Cell::Null, Cell::Int));
    }
    cells
}

// _features: every supports_* flag that is true, its prefix dropped, sorted; fast_mode counts as one.
#[must_use]
pub(crate) fn feature_cells(row: &ModelGroupInfoProxy) -> Vec<Cell> {
    let flags = [
        ("parallel_function_calling", row.supports_parallel_calls.0),
        ("vision", row.supports_vision.0),
        ("web_search", row.supports_web_search.0),
        ("url_context", row.supports_url_context.0),
        ("reasoning", row.supports_reasoning.0),
        ("function_calling", row.supports_function_calling.0),
        ("fast_mode", row.supports_fast_mode.0),
    ];
    let mut enabled: Vec<&str> = flags
        .iter()
        .filter(|(_field, value)| *value)
        .map(|(field, _value)| *field)
        .collect();
    enabled.sort_unstable();
    enabled
        .into_iter()
        .map(|name| Cell::Text(name.to_owned()))
        .collect()
}

fn unique_names(names: &[String]) -> Vec<&str> {
    let mut unique: Vec<&str> = Vec::new();
    for name in names {
        let candidate = name.as_str();
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    unique
}

fn optional_text(value: Option<&str>) -> Cell {
    value.map_or(Cell::Null, |text| Cell::Text(text.to_owned()))
}

fn text_cells(values: &[String]) -> Vec<Cell> {
    values
        .iter()
        .map(|value| Cell::Text(value.clone()))
        .collect()
}
