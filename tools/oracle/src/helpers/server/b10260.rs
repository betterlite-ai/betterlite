use std::collections::BTreeMap;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    model: String,
    custom_llm_provider: Option<String>,
    #[serde(default)]
    model_list: Vec<ModelEntry>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let router = ProxyRouter::build(RouterParts {
            entries: input.model_list.clone(),
            generated_ids: Vec::new(),
            settings: RouterSettings::default(),
            model_group_alias: IndexMap::new(),
            routing_groups: None,
            search_tools: Vec::new(),
            cache_responses: false,
            environment: BTreeMap::new(),
            construction: RouterConstruction::default(),
            timezones: TimeZoneDatabase::from_env(),
        })
        .or_value_error()?;
        let answer = router.model_info(&input.model, input.custom_llm_provider.as_deref());
        Ok(serde_json::to_value(answer)?)
    }
}
