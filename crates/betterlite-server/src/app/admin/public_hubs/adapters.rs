use std::sync::Arc;

use betterlite_config::sections::model_management::public_model_groups;
use betterlite_config::sections::public_discovery::UsefulLink;
use betterlite_models::model_metadata_resolution::finalize::finalize;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_server_management::model_public_settings::request::UsefulLinkValue;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::public_endpoints::hub_surface::error::HubSurfaceError;
use betterlite_server_ops::public_endpoints::hub_surface::{PublicCostMap, UsefulLinks};
use betterlite_server_ops::public_endpoints::model_hub::ports::{
    CatalogError, ModelGroupCatalog, PublicModelGroups, RouterSource,
};
use indexmap::IndexMap;
use serde_json::value::RawValue;

use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::source::model_group_info;
use crate::router_views::RouterViews;

const PUBLIC_MODEL_GROUPS: &str = "public_model_groups";
const USEFUL_LINKS: &str = "public_model_groups_links";

// llm_router read per request, so a router the database sync installs later shows on the next hub call
pub(super) struct InstalledRouter {
    pub(super) views: Arc<RouterViews>,
}

impl RouterSource for InstalledRouter {
    fn current(&self) -> Option<Arc<dyn ModelGroupCatalog>> {
        let view = self.views.current()?;
        Some(Arc::new(RouterGroups {
            router: view.router,
        }))
    }
}

struct RouterGroups {
    router: Arc<ProxyRouter>,
}

impl ModelGroupCatalog for RouterGroups {
    fn model_group_info(&self, name: &str) -> Result<Option<ModelGroupInfo>, CatalogError> {
        model_group_info(&self.router, name).map_err(|error| {
            tracing::error!(%error, model_group = name, "the router's model group lookup failed");
            CatalogError::Lookup
        })
    }
}

// B839's make_public writes the override store; the config value stands until then
pub(super) struct PublishedGroups {
    pub(super) overrides: Arc<RuntimeOverrides>,
    pub(super) seed: Option<Vec<String>>,
}

impl PublicModelGroups for PublishedGroups {
    fn groups(&self) -> Option<Vec<String>> {
        self.overrides
            .current(PUBLIC_MODEL_GROUPS, &self.seed, |value| {
                public_model_groups(Some(value))
            })
    }
}

pub(super) struct SavedLinks {
    pub(super) overrides: Arc<RuntimeOverrides>,
    pub(super) seed: IndexMap<String, UsefulLinkValue>,
}

impl UsefulLinks for SavedLinks {
    fn current(&self) -> IndexMap<String, UsefulLinkValue> {
        self.overrides.current(USEFUL_LINKS, &self.seed, |value| {
            serde_json::from_value::<IndexMap<String, UsefulLinkValue>>(value.clone())
        })
    }
}

// litellm_settings.public_model_groups_links as the config loaded it, in the shape the useful-links save writes
pub(super) fn configured_links(
    links: &IndexMap<String, UsefulLink>,
) -> IndexMap<String, UsefulLinkValue> {
    let mut values = IndexMap::new();
    for (name, link) in links {
        let value = match link {
            UsefulLink::Url(url) => UsefulLinkValue::Url(url.clone()),
            UsefulLink::Entry(entry) => {
                let mut fields = IndexMap::new();
                if let Some(url) = &entry.url {
                    fields.insert(String::from("url"), url.clone());
                }
                if let Some(index) = &entry.index {
                    fields.insert(String::from("index"), index.clone());
                }
                fields.extend(entry.other.clone());
                UsefulLinkValue::Entry(fields)
            }
        };
        values.insert(name.clone(), value);
    }
    values
}

// litellm.model_cost: the installed router's map with its registrations, else the store every catalog reload swaps
pub(super) struct LiveCostMap {
    pub(super) router: Arc<RouterHandle>,
}

impl PublicCostMap for LiveCostMap {
    fn current(&self) -> Result<Box<RawValue>, HubSurfaceError> {
        let entries = match self.router.get() {
            Some(installed) => installed.cost_map_snapshot().entries.clone(),
            None => self.router.cost_store().load().cost_map.entries.clone(),
        };
        let finalized = finalize(entries).map_err(HubSurfaceError::Finalize)?;
        let text = serde_json::to_string(&finalized.entries).map_err(HubSurfaceError::CostMap)?;
        RawValue::from_string(text).map_err(HubSurfaceError::CostMap)
    }
}
