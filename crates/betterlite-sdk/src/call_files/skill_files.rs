use super::{FILE_KEY, files_from_payload};
use crate::call_setup::RequestMap;
use betterlite_core::api::skills::transport::{SkillFile, SkillFileError, SkillFileSource};
use betterlite_models::decisions::Json;
use std::sync::{Mutex, PoisonError};
const FILES_KEY: &str = "files";
// A skill call's file items resolved against the call's blobs, the one SkillFileSource the package and the proxy build
pub struct SkillFiles {
    blobs: Mutex<Vec<Vec<u8>>>,
}
impl SkillFiles {
    #[must_use]
    pub const fn new(blobs: Vec<Vec<u8>>) -> Self {
        Self {
            blobs: Mutex::new(blobs),
        }
    }
}
impl SkillFileSource for SkillFiles {
    fn resolve(&self, _provider: &str, items: &[Json]) -> Result<Vec<SkillFile>, SkillFileError> {
        if items
            .iter()
            .any(|item| !matches!(item, Json::Object(fields) if fields.contains_key(FILE_KEY)))
        {
            return Err(SkillFileError);
        }
        let mut payload = RequestMap::new();
        payload.insert(FILES_KEY.to_owned(), Json::List(items.to_vec()));
        let mut owned = self.blobs.lock().unwrap_or_else(PoisonError::into_inner);
        let found =
            files_from_payload(&payload, owned.as_mut_slice()).map_err(|_error| SkillFileError)?;
        drop(owned);
        Ok(found
            .into_iter()
            .map(|(_key, file)| SkillFile {
                name: file.name,
                content_type: file.content_type,
                bytes: file.bytes,
            })
            .collect())
    }
}
