use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::{
    FallbackChainEntry as Entry, FallbackTarget as Target,
};
use betterlite_config::sections::settings::{DbRow, SettingsStore};
use betterlite_config::types::Config;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::decode_config_json;
use betterlite_db::resource_repository::config::{ConfigError, ConfigRepository};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::source::CatalogStore;
use betterlite_router::fallback_plans::chains::{ProviderNames, get_fallback_model_group};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{from_slice, from_value, to_value, to_vec};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::sync::{OnceCell, Semaphore, watch};
pub mod error;
mod tests;
use self::error::FallbackError as Failure;
const ROW: &str = "router_settings";
type Plans = BTreeMap<Kind, Vec<Entry>>;
type Snapshot = watch::Sender<Arc<Plans>>;
type Outcome = Result<Reply, Failure>;
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, strum::Display)]
#[strum(serialize_all = "snake_case")]
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    General,
    ContextWindow,
    ContentPolicy,
}
impl Kind {
    const fn key(self) -> &'static str {
        match self {
            Self::General => "fallbacks",
            Self::ContextWindow => "context_window_fallbacks",
            Self::ContentPolicy => "content_policy_fallbacks",
        }
    }
}
#[serde_with::skip_serializing_none]
#[derive(Debug, Serialize)]
pub struct Reply {
    pub model: String,
    pub fallback_type: Kind,
    pub fallback_models: Option<Vec<String>>,
    pub message: Option<String>,
}
#[async_trait]
pub trait Repository: Send + Sync {
    async fn read(&self) -> Result<Option<JsonData>, ConfigError>;
    async fn write(&self, data: JsonData) -> Result<(), ConfigError>;
}
fn config_row<'db>(db: &'db PostgresStore, available: &'db Availability) -> ConfigRepository<'db> {
    let client = PrismaClient {
        writer: db,
        reader: db,
        availability: available,
    };
    ConfigRepository::new(Some(client), true)
}
#[async_trait]
impl Repository for PostgresStore {
    async fn read(&self) -> Result<Option<JsonData>, ConfigError> {
        let availability = Availability::default();
        let row = config_row(self, &availability).get_param(ROW).await?;
        Ok(row.map(|param| param.param_value))
    }
    async fn write(&self, data: JsonData) -> Result<(), ConfigError> {
        let availability = Availability::default();
        config_row(self, &availability).set_param(ROW, data).await?;
        Ok(())
    }
}
type Store = Option<Arc<dyn Repository>>;
type Models = Option<BTreeSet<String>>;
pub struct Service {
    initial: Plans,
    models: Models,
    store: Store,
    yaml: SettingsStore,
    live: OnceCell<Snapshot>,
    writer: Semaphore,
    registry: JSONProviderRegistry,
    // the provider of a bare model name comes from the map the store holds when the lookup runs
    model_cost: Arc<CatalogStore>,
}
impl Service {
    #[must_use]
    pub fn new(
        config: &Config,
        yaml: SettingsStore,
        store: Store,
        models: Models,
        model_cost: Arc<CatalogStore>,
    ) -> Self {
        let plans = &config.sections.fallback_plans;
        Self {
            initial: BTreeMap::from([
                (Kind::General, plans.fallbacks.clone()),
                (Kind::ContextWindow, plans.context_window_fallbacks.clone()),
                (Kind::ContentPolicy, plans.content_policy_fallbacks.clone()),
            ]),
            models,
            store,
            yaml,
            live: OnceCell::new(),
            writer: Semaphore::new(1),
            registry: JSONProviderRegistry::load(),
            model_cost,
        }
    }
    async fn load(&self) -> Result<(SettingsStore, Plans), Failure> {
        let (mut settings, mut plans) = (self.yaml.clone(), self.initial.clone());
        let Some(store) = &self.store else {
            return Ok((settings, plans));
        };
        let Some(data) = store.read().await? else {
            return Ok((settings, plans));
        };
        settings.apply_db_row(DbRow::RouterSettings, from_slice(&to_vec(&data)?)?);
        for (kind, chain) in &mut plans {
            if let Some(value) = settings.get(kind.key()) {
                *chain = from_value(value.clone())?;
            }
        }
        Ok((settings, plans))
    }
    async fn restore(&self) -> Snapshot {
        let plans = match self.load().await {
            Ok((_, plans)) => plans,
            Err(error) => {
                tracing::warn!(%error, "using configured fallback plans");
                self.initial.clone()
            }
        };
        watch::Sender::new(Arc::new(plans))
    }
    pub async fn get(&self, model: &str, kind: Kind) -> Outcome {
        let models = self.models.as_ref().ok_or(Failure::NoRouter)?;
        let live = self.live.get_or_init(|| self.restore()).await;
        let model_cost = self.model_cost.load();
        let names = ProviderNames {
            catalog: &model_cost.catalog,
            known_model_names: models,
            custom_providers: &BTreeSet::new(),
            environment: &BTreeMap::new(),
            registry: &self.registry,
        };
        let snapshot = Arc::clone(&live.borrow());
        let matched = snapshot
            .get(&kind)
            .and_then(|chain| get_fallback_model_group(chain, model, &names))
            .filter(|found| !found.targets.is_empty())
            .ok_or_else(|| Failure::Missing(kind, model.to_owned()))?;
        let mut targets = Vec::with_capacity(matched.targets.len());
        for target in matched.targets {
            let Target::Model(name) = target else {
                return Err(Failure::Parameters);
            };
            targets.push(name.clone());
        }
        Ok(Reply {
            model: model.to_owned(),
            fallback_type: kind,
            fallback_models: Some(targets),
            message: None,
        })
    }
    pub async fn change(&self, model: &str, kind: Kind, targets: Option<Vec<String>>) -> Outcome {
        let models = self.models.as_ref().ok_or(Failure::NoRouter)?;
        if let Some(names) = &targets {
            validate(models, model, names)?;
        }
        let store = self.store.as_ref().ok_or(Failure::Disabled)?;
        let _permit = self.writer.acquire().await?;
        let (settings, plans) = self.load().await?;
        let mut row = settings.resolved();
        let stored = row.remove(kind.key()).map(from_value).transpose()?;
        let mut chain = stored.unwrap_or_default();
        let action = edit(&mut chain, model, targets.as_deref())
            .ok_or_else(|| Failure::Missing(kind, model.to_owned()))?;
        row.insert(kind.key().to_owned(), to_value(&chain)?);
        let data = decode_config_json(&to_vec(&row)?).map_err(ConfigError::Json)?;
        let start = async { watch::Sender::new(Arc::new(plans)) };
        let live = self.live.get_or_init(|| start).await;
        store.write(data).await?;
        live.send_modify(|current| Arc::make_mut(current).extend([(kind, chain)]));
        tracing::info!(model, %kind, action, "fallback configuration changed");
        Ok(Reply {
            model: model.to_owned(),
            fallback_type: kind,
            fallback_models: targets,
            message: Some(format!("Fallback configuration {action} successfully")),
        })
    }
}
fn validate(models: &BTreeSet<String>, model: &str, targets: &[String]) -> Result<(), Failure> {
    if !models.contains(model) {
        return Err(Failure::Unknown(model.to_owned(), models.clone()));
    }
    let unknown = targets.iter().filter(|name| !models.contains(*name));
    let invalid: Vec<_> = unknown.map(String::as_str).collect();
    if !invalid.is_empty() {
        return Err(Failure::Invalid(invalid.join("', '"), models.clone()));
    }
    if targets.iter().any(|name| name == model) {
        return Err(Failure::Recursive(model.to_owned()));
    }
    Ok(())
}
fn edit(chain: &mut Vec<Entry>, model: &str, targets: Option<&[String]>) -> Option<&'static str> {
    let matches = |entry: &Entry| matches!(entry, Entry::Group(group) if group.contains_key(model));
    if let Some(names) = targets {
        let values = names.iter().cloned().map(Target::Model).collect();
        let new = Entry::Group(IndexMap::from([(model.to_owned(), values)]));
        if let Some(entry) = chain.iter_mut().find(|entry| matches(entry)) {
            *entry = new;
            return Some("updated");
        }
        chain.push(new);
        return Some("created");
    }
    let previous = chain.len();
    chain.retain(|entry| !matches(entry));
    (previous != chain.len()).then_some("deleted")
}
