use std::collections::BTreeMap;
use std::fmt::Display;
use std::future::{Future, ready};
use std::io;
use std::slice;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_router::bandit_math::sampler::{QualitySampler, ScriptedSampler};
use betterlite_router::semantic_router::service::{CallerContext, RouteEmbedder};
use betterlite_router::strategy_registration::declarations::{Declarations, declarations};
use betterlite_router::strategy_registration::registry::{Registries, Registry};
use betterlite_router::strategy_registration::{Ports, Release, StrategyRegistration};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Payload>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    // the model_list the Router starts with; every entry names its model_info.id
    model_list: Vec<Entry>,
    #[serde(default)]
    steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    model_name: String,
    litellm_params: Json,
    model_info: Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Info {
    id: String,
    #[serde(flatten)]
    extra: IndexMap<String, Json>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Upsert(Box<Entry>),
    Delete(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Fields {
    // the registries after the start and after each step
    snapshots: Vec<Snapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    auto: Vec<Slot>,
    complexity: Vec<Slot>,
    quality: Vec<Slot>,
    adaptive: Vec<Slot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Slot {
    model_name: String,
    tags: Vec<String>,
    default_model: Option<String>,
}

// the cases declare no auto_router deployment, so nothing embeds
struct Unused;

impl RouteEmbedder for Unused {
    type Error = io::Error;

    fn embed_documents(
        &self,
        _model: &str,
        _texts: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        ready(Ok(Vec::new()))
    }

    fn embed_query(
        &self,
        _model: &str,
        _text: String,
        _raw_text: &str,
        _caller: &CallerContext,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        ready(Ok(Vec::new()))
    }
}

fn sampler() -> QualitySampler {
    QualitySampler::Scripted(Box::new(ScriptedSampler {
        samples: Vec::new(),
        position: 0,
    }))
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let registration = StrategyRegistration {
        ports: Ports {
            embedder: Arc::new(Unused),
            classifier: None,
            capability: None,
            gateway: None,
            clock: Arc::new(|| 0.0_f64),
            sampler,
            plugins: BTreeMap::new(),
        },
        published: ArcSwap::from_pointee(Registries::default()),
        writes: Mutex::new(()),
    };
    let mut entries = input.0.model_list.clone();
    let declared = load(&entries)?;
    for deployment in &declared.markers {
        // ignore_invalid_deployments drops a router that fails to build
        drop(registration.upsert(None, deployment, &declared.facts));
    }
    registration
        .finalize_adaptive(&declared.markers, &declared.facts)
        .map_err(invalid)?;
    let mut snapshots = vec![snapshot(&registration)?];
    for step in &input.0.steps {
        apply(&registration, &mut entries, step)?;
        snapshots.push(snapshot(&registration)?);
    }
    Ok(ProbeOutput::StrategyRegistration(Output(Box::new(
        Fields { snapshots },
    ))))
}

// Keep the old model list when either config validation or strategy construction rejects an edit.
fn apply(
    registration: &StrategyRegistration<Unused>,
    entries: &mut Vec<Entry>,
    step: &Step,
) -> Result<(), OperationError> {
    let (id, edit) = match step {
        Step::Upsert(row) => (&row.model_info.id, Some(row.as_ref())),
        Step::Delete(id) => (id, None),
    };
    let mut next = entries.clone();
    let position = next.iter().position(|row| row.model_info.id == *id);
    let old = position.map(|index| next.remove(index));
    if old.as_ref() == edit {
        return Ok(());
    }
    let previous = load(old.as_slice())?.markers.pop();
    let release = previous.as_ref().map(|row| Release {
        model: &row.model,
        key: &row.key,
    });
    next.extend(edit.cloned());
    let Ok(declared) = load(&next) else {
        return Ok(());
    };
    let incoming = match edit {
        Some(row) => load(slice::from_ref(row))?.markers.pop(),
        None => None,
    };
    match (incoming, release) {
        (Some(deployment), slot) => {
            let result = registration.upsert(slot.as_ref(), &deployment, &declared.facts);
            if result.is_err() {
                return Ok(());
            }
        }
        (None, Some(slot)) => drop(registration.release(&slot)),
        (None, None) => {}
    }
    registration
        .finalize_adaptive(&declared.markers, &declared.facts)
        .map_err(invalid)?;
    *entries = next;
    Ok(())
}

fn invalid<E>(error: E) -> OperationError
where
    E: Display,
{
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}

fn load(entries: &[Entry]) -> Result<Declarations, OperationError> {
    let document = BTreeMap::from([("model_list", entries)]);
    let source = serde_json::to_string(&document).map_err(invalid)?;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .map_err(invalid)?;
    declarations(&config).map_err(invalid)
}

fn snapshot(registration: &StrategyRegistration<Unused>) -> Result<Snapshot, OperationError> {
    let published = registration.published.load_full();
    // a request with no user turn routes to the quality router's default model
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role": "system", "content": "hi"}]"#).map_err(invalid)?;
    Ok(Snapshot {
        auto: slots(&published.semantic, |_router| Ok(None))?,
        complexity: slots(&published.complexity, |strategy| {
            Ok(Some(strategy.default_model.clone()))
        })?,
        quality: slots(&published.quality, |router| {
            let mut metadata = None;
            router
                .pre_route(Some(&messages), &mut metadata)
                .map(|route| route.map(|routed| routed.model))
                .map_err(invalid)
        })?,
        adaptive: slots(&published.adaptive, |_entry| Ok(None))?,
    })
}

fn slots<S, F>(registry: &Registry<S>, default_model: F) -> Result<Vec<Slot>, OperationError>
where
    F: Fn(&S) -> Result<Option<String>, OperationError>,
{
    let mut found = Vec::new();
    for (model_name, tagged) in &registry.entries {
        for entry in tagged {
            found.push(Slot {
                model_name: model_name.clone(),
                tags: entry.tags.clone(),
                default_model: default_model(&entry.strategy)?,
            });
        }
    }
    Ok(found)
}
