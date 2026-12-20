use std::collections::BTreeMap;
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
    model_list: Vec<Json>,
    #[serde(default)]
    steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Upsert(Json),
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
            clock: Arc::new(|| 0.0_f64),
            sampler,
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
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    let mut snapshots = vec![snapshot(&registration)?];
    for step in &input.0.steps {
        match step {
            Step::Upsert(entry) => upsert(&registration, &mut entries, entry)?,
            Step::Delete(id) => delete(&registration, &mut entries, id)?,
        }
        snapshots.push(snapshot(&registration)?);
    }
    Ok(ProbeOutput::StrategyRegistration(Output(Box::new(
        Fields { snapshots },
    ))))
}

// upsert_deployment: an unchanged entry is a no-op, an edit moves to the end, a failed build keeps the old one serving
fn upsert(
    registration: &StrategyRegistration<Unused>,
    entries: &mut Vec<Json>,
    entry: &Json,
) -> Result<(), OperationError> {
    if entries.contains(entry) {
        return Ok(());
    }
    let id = identity(entry);
    let position = entries.iter().position(|existing| identity(existing) == id);
    let previous = position.map(|index| entries.remove(index));
    entries.push(entry.clone());
    let declared = load(entries)?;
    let outgoing = match &previous {
        Some(old) => load(slice::from_ref(old))?.markers.pop(),
        None => None,
    };
    let release = outgoing.as_ref().map(|old| Release {
        model: &old.model,
        key: &old.key,
    });
    let built = match (load(slice::from_ref(entry))?.markers.pop(), &release) {
        (Some(deployment), _) => registration
            .upsert(release.as_ref(), &deployment, &declared.facts)
            .is_ok(),
        (None, Some(old)) => {
            drop(registration.release(old));
            true
        }
        (None, None) => true,
    };
    if built {
        drop(registration.finalize_adaptive(&declared.markers, &declared.facts));
    } else {
        entries.pop();
        entries.extend(previous);
    }
    Ok(())
}

fn delete(
    registration: &StrategyRegistration<Unused>,
    entries: &mut Vec<Json>,
    id: &str,
) -> Result<(), OperationError> {
    let Some(index) = entries
        .iter()
        .position(|existing| identity(existing) == Some(id))
    else {
        return Ok(());
    };
    let removed = entries.remove(index);
    if let Some(deployment) = load(slice::from_ref(&removed))?.markers.pop() {
        drop(registration.release(&Release {
            model: &deployment.model,
            key: &deployment.key,
        }));
    }
    Ok(())
}

fn identity(entry: &Json) -> Option<&str> {
    let Json::Object(fields) = entry else {
        return None;
    };
    let Some(Json::Object(info)) = fields.get("model_info") else {
        return None;
    };
    let Some(Json::Text(id)) = info.get("id") else {
        return None;
    };
    Some(id)
}

// the model_list read the way a config file is read, so each marker reaches its constructor through its sections
fn load(entries: &[Json]) -> Result<Declarations, OperationError> {
    let mut document = IndexMap::new();
    document.insert("model_list".to_owned(), Json::List(entries.to_vec()));
    let source = serde_json::to_string(&Json::Object(document)).map_err(|error| {
        OperationError::InvalidRequest {
            message: error.to_string(),
        }
    })?;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })?;
    declarations(&config).map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })
}

fn snapshot(registration: &StrategyRegistration<Unused>) -> Result<Snapshot, OperationError> {
    let published = registration.published.load_full();
    // a request with no user turn routes to the quality router's default model
    let messages: Vec<Message> = serde_json::from_str(r#"[{"role": "system", "content": "hi"}]"#)
        .map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })?;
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
                .map_err(|error| OperationError::InvalidRequest {
                    message: error.to_string(),
                })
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
