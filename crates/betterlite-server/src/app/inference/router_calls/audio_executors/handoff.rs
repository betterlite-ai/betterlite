use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::hashing::get_audio_file_content_hash;
use betterlite_openai::api::audio_file_input::{AudioFile, ProcessedAudioFile};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use secrecy::SecretString;
use uuid::Uuid;

use crate::api::audio_routes::calls::{ServedSpeech, text_field};
use crate::api::audio_routes::upload::NoFiles;

pub(crate) struct Media {
    fields: BTreeSet<String>,
    pub(super) api_key: Option<SecretString>,
    pub(super) voice: Option<Json>,
    pub(super) upload: Option<ProcessedAudioFile>,
    pub(crate) speech: Mutex<Option<ServedSpeech>>,
}

impl Media {
    pub(super) fn transcription_args(&self, args: &JsonObject) -> JsonObject {
        let mut data = args.clone();
        data.retain(|name, _| {
            if name == "file" || name.starts_with("_betterlite_") {
                return false;
            }
            self.fields.contains(name)
                || matches!(name.as_str(), "api_key" | "drop_params" | "extra_headers")
                || (!is_litellm_owned_kwarg(name)
                    && !matches!(
                        name.as_str(),
                        "timeout" | "base_url" | "organization" | "project"
                    ))
        });
        data
    }
}

pub(crate) struct UploadHandoff {
    pub(in crate::app::inference::router_calls) identify: fn() -> Uuid,
    pub(in crate::app::inference::router_calls) entries: Mutex<BTreeMap<String, Arc<Media>>>,
}

pub(crate) struct Registration<'call> {
    handoff: &'call UploadHandoff,
    pub(crate) id: String,
    pub(crate) media: Arc<Media>,
}

impl UploadHandoff {
    pub(crate) fn register(
        &self,
        upload: Option<ProcessedAudioFile>,
        request: &JsonObject,
        api_key: Option<SecretString>,
    ) -> Result<Registration<'_>, GenericError> {
        let id = (self.identify)().to_string();
        let media = Arc::new(Media {
            upload,
            fields: request.keys().cloned().collect(),
            api_key,
            voice: request
                .get("voice")
                .filter(|voice| matches!(voice, Json::Object(_)))
                .cloned(),
            speech: Mutex::default(),
        });
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Entry::Vacant(slot) = entries.entry(id.clone()) else {
            return Err(GenericError::from(plain_error("duplicate audio handoff")));
        };
        slot.insert(Arc::clone(&media));
        drop(entries);
        Ok(Registration {
            handoff: self,
            id,
            media,
        })
    }

    // A user_config request's router reads the media the route registered on the proxy's handoff
    pub(crate) fn share(&self, id: &str, media: Arc<Media>) -> Registration<'_> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.insert(id.to_owned(), Arc::clone(&media));
        drop(entries);
        Registration {
            handoff: self,
            id: id.to_owned(),
            media,
        }
    }

    pub(crate) fn get(&self, id: &str) -> Option<Arc<Media>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    // function_setup hashes the upload into metadata.file_checksum, which the call's own object logs as its messages
    pub(super) fn stamp_checksum(&self, args: &mut JsonObject) {
        let Some(media) = text_field(args, "file").and_then(|id| self.get(id)) else {
            return;
        };
        let Some(upload) = &media.upload else {
            return;
        };
        let mut file = AudioFile::Bytes(&upload.file_content);
        let checksum = Json::Text(get_audio_file_content_hash(&mut file, &NoFiles));
        let mut metadata = match args.shift_remove("metadata") {
            Some(Json::Object(fields)) => fields,
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => JsonObject::new(),
        };
        metadata.insert("file_checksum".to_owned(), checksum);
        args.insert("metadata".to_owned(), Json::Object(metadata));
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let entries = &self.handoff.entries;
        let mut locked = entries.lock().unwrap_or_else(PoisonError::into_inner);
        locked.remove(&self.id);
    }
}
