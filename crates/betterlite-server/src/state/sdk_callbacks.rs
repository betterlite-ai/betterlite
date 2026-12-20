pub mod code_interpreter;
pub mod compression;
pub mod error;
pub mod list;
pub mod names;
mod tests;
pub mod websearch;

use std::mem;
use std::sync::{Arc, RwLock};

use betterlite_config::types::Config;
use betterlite_logging::registry::error::RegistryError;

use super::shared::Shared;
use error::SdkCallbackError;
use list::{SdkCallbackEntry, SdkCallbackList};
use names::InterceptionName;

pub struct BuildInputs<'config> {
    pub config: &'config Config,
    pub shared: &'config Shared,
}

#[derive(Default)]
pub struct Slot {
    current: RwLock<Arc<SdkCallbackList>>,
}

impl Slot {
    pub fn snapshot(&self) -> Result<Arc<SdkCallbackList>, SdkCallbackError> {
        self.current
            .read()
            .map(|current| Arc::clone(&current))
            .map_err(|_poisoned| SdkCallbackError::Poisoned)
    }

    pub fn contains(&self, name: &str) -> Result<bool, SdkCallbackError> {
        self.snapshot()
            .map(|list| list.entries.iter().any(|entry| entry.name == name))
    }

    pub fn replace(
        &self,
        name: &str,
        entry: Option<SdkCallbackEntry>,
    ) -> Result<(), SdkCallbackError> {
        self.update(|current| {
            current
                .iter()
                .filter(|registered| registered.name != name)
                .cloned()
                .chain(entry)
                .collect()
        })
    }

    pub fn install(&self, config: &Config, shared: &Shared) -> Result<(), RegistryError> {
        let inputs = BuildInputs { config, shared };
        let mut entries = Vec::new();
        for name in &config.sections.callback_settings.callbacks {
            let Some(interception) = InterceptionName::from_name(name) else {
                continue;
            };
            let entry = match interception {
                InterceptionName::Compression => compression::build(&inputs),
                InterceptionName::Websearch => websearch::build(&inputs),
                InterceptionName::CodeInterpreter => code_interpreter::build(&inputs),
            }?;
            entries.push(entry);
        }
        self.update(|_| entries)
            .map_err(|error| RegistryError::UnavailableAdapter {
                name: error.to_string(),
            })
    }

    fn update<Edit>(&self, edit: Edit) -> Result<(), SdkCallbackError>
    where
        Edit: FnOnce(&[SdkCallbackEntry]) -> Vec<SdkCallbackEntry>,
    {
        let mut current = self
            .current
            .write()
            .map_err(|_poisoned| SdkCallbackError::Poisoned)?;
        let entries = edit(&current.entries);
        // Release the lock before dropping the last reference to a removed callback.
        let previous = mem::replace(&mut *current, Arc::new(SdkCallbackList { entries }));
        drop(current);
        drop(previous);
        Ok(())
    }
}
