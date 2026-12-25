use std::collections::{BTreeMap, BTreeSet};

use betterlite_server_management::list_api::plan::types::ComparisonOp;
use betterlite_server_management::list_api::plan::types::FilterOp;
use betterlite_server_management::list_api::plan::types::FilterSpec;
use betterlite_server_management::list_api::plan::types::FilterType;
use betterlite_server_management::list_api::plan::types::ListSpec;
use betterlite_server_management::list_api::plan::types::SortKey;

// MODEL_HUB_LIST_SPEC: model groups, model_group searchable, default sort and page as the source declares them.
#[must_use]
pub(crate) fn list_spec() -> ListSpec {
    let mut filters = BTreeMap::new();
    filters.insert(
        String::from("mode"),
        text_filter(&[FilterOp::Compare(ComparisonOp::Eq), FilterOp::In]),
    );
    filters.insert(
        String::from("providers"),
        text_filter(&[FilterOp::Compare(ComparisonOp::Contains), FilterOp::In]),
    );
    filters.insert(String::from("features"), text_filter(&[FilterOp::In]));
    ListSpec {
        resource: String::from("model groups"),
        sortable: [
            "model_group",
            "mode",
            "providers",
            "max_input_tokens",
            "max_output_tokens",
            "input_cost_per_token",
            "output_cost_per_token",
            "rpm",
            "tpm",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        searchable: BTreeSet::from([String::from("model_group")]),
        filters,
        default_sort: vec![SortKey {
            field: String::from("model_group"),
            descending: false,
        }],
        default_page_size: 50,
        max_page_size: 100,
        tiebreaker: String::from("model_group"),
    }
}

// MODEL_HUB_FACETS: the three accepted facet names and the cell each one lists.
#[must_use]
pub(crate) fn facet_field(facet: &str) -> Option<&'static str> {
    match facet {
        "providers" => Some("providers"),
        "modes" => Some("mode"),
        "features" => Some("features"),
        _ => None,
    }
}

fn text_filter(ops: &[FilterOp]) -> FilterSpec {
    FilterSpec {
        value_type: FilterType::Text,
        ops: ops.iter().copied().collect(),
    }
}
