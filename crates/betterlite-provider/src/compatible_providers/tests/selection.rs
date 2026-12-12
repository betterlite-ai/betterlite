#![cfg(test)]

use super::Families;
use betterlite_context::chat_config_selection::facts::ModelFamilyProbe as _;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use rstest::rstest;
use std::collections::BTreeSet;

#[rstest]
#[case::ordinary("gpt-4o", false, false, true, false)]
#[case::reasoning("gpt-5", false, true, false, true)]
#[case::o_series("o3", true, false, true, false)]
#[case::unknown("unknown", false, false, false, false)]
fn family_probe_uses_catalog_and_reasoning_names(
    #[case] model: &str,
    #[case] o_series: bool,
    #[case] gpt: bool,
    #[case] known: bool,
    #[case] azure: bool,
) {
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::from([String::from("gpt-4o"), String::from("o3")]),
        text_models: BTreeSet::new(),
    };
    let probe = Families(&catalog);
    assert_eq!(probe.openai_o_series(model), o_series);
    assert_eq!(probe.openai_gpt_5(model), gpt);
    assert_eq!(probe.openai_catalog_model(model), known);
    assert_eq!(probe.azure_gpt_5(model), azure);
}
