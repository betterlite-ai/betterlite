use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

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
    pub(super) voice: Option<Json>,
    pub(super) upload: Option<ProcessedAudioFile>,
    pub(crate) speech: Mutex<Option<ServedSpeech>>,
}

impl Media {
    pub(super) fn transcription_args(&self, args: &JsonObject) -> JsonObject {
        // Keep caller extras for validation, but exclude router internals from the multipart form.
        let mut data = args.clone();
        data.retain(|name, _| {
            name != "file"
                && (self.fields.contains(name)
                    || matches!(
                        name.as_str(),
                        "model"
                            | "api_key"
                            | "language"
                            | "prompt"
                            | "user"
                            | "response_format"
                            | "temperature"
                            | "timestamp_granularities"
                            | "drop_params"
                            | "include"
                    ))
        });
        data
    }
}

#[derive(Default)]
pub(crate) struct UploadHandoff {
    entries: Mutex<BTreeMap<String, Arc<Media>>>,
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
            voice: request
                .get("voice")
                .filter(|value| matches!(value, Json::Object(_)))
                .cloned(),
            speech: Mutex::default(),
        });
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Entry::Vacant(slot) = entries.entry(id.to_owned()) else {
            return Err(GenericError::from(plain_error(
                "the audio call id is already in use",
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
