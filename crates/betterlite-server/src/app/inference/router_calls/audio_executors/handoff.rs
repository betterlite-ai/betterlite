use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;

use crate::api::audio_routes::calls::ServedSpeech;

// A single call's JSON arguments travel through retries. Its file and live speech stream stay here.
#[derive(Default)]
pub(crate) struct Media {
    fields: BTreeSet<String>,
    speech_args: JsonObject,
    pub(super) upload: Option<ProcessedAudioFile>,
    pub(crate) speech: Mutex<Option<ServedSpeech>>,
}

impl Media {
    pub(super) fn restore_speech(&self, args: &mut JsonObject) {
        // Only caller credentials may bypass SpeechCallInput::route's provider-switch checks.
        if args.contains_key("custom_llm_provider")
            || self.speech_args.contains_key("custom_llm_provider")
        {
            args.shift_remove("api_key");
            args.shift_remove("extra_headers");
        }
        args.extend(self.speech_args.clone());
    }

    pub(super) fn transcription_args(&self, args: &JsonObject) -> JsonObject {
        let mut data = args.clone();
        data.retain(|name, _| {
            if name == "file" || name.starts_with("_betterlite_") {
                return false;
            }
            self.fields.contains(name)
                || matches!(name.as_str(), "api_key" | "drop_params")
                || (!is_litellm_owned_kwarg(name)
                    && !matches!(
                        name.as_str(),
                        "timeout" | "extra_headers" | "base_url" | "organization" | "project"
                    ))
        });
        data
    }
}

#[derive(Default)]
pub(crate) struct UploadHandoff {
    pub(in crate::app::inference::router_calls) entries: Mutex<BTreeMap<String, Arc<Media>>>,
}

pub(crate) struct Registration<'call> {
    handoff: &'call UploadHandoff,
    id: &'call str,
    pub(crate) media: Arc<Media>,
}

impl UploadHandoff {
    pub(crate) fn register<'call>(
        &'call self,
        id: &'call str,
        upload: Option<ProcessedAudioFile>,
        request: &JsonObject,
    ) -> Result<Registration<'call>, GenericError> {
        let media = Arc::new(Media {
            upload,
            fields: request.keys().cloned().collect(),
            speech_args: request
                .iter()
                .filter(|(name, value)| {
                    matches!(
                        name.as_str(),
                        "voice" | "api_key" | "extra_headers" | "custom_llm_provider"
                    ) && !matches!(value, Json::Null)
                })
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
            speech: Mutex::default(),
        });
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Entry::Vacant(slot) = entries.entry(id.to_owned()) else {
            return Err(GenericError::from(plain_error(
                "duplicate internal audio registration",
            )));
        };
        slot.insert(Arc::clone(&media));
        drop(entries);
        Ok(Registration {
            handoff: self,
            id,
            media,
        })
    }

    pub(crate) fn get(&self, id: &str) -> Option<Arc<Media>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }
}

// Drop also runs if the HTTP request is cancelled while waiting on the provider.
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.handoff
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(self.id);
    }
}
