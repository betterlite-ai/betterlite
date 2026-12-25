use super::error::CallError;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Semaphore;
#[derive(Default)]
pub struct CallLimits {
    semaphores: Mutex<BTreeMap<String, (usize, Arc<Semaphore>)>>,
}
impl CallLimits {
    pub fn semaphore(
        &self,
        server_id: &str,
        limit: Option<i64>,
    ) -> Result<Option<Arc<Semaphore>>, CallError> {
        let Some(positive) = limit.filter(|value| *value > 0) else {
            return Ok(None);
        };
        let size = usize::try_from(positive).map_err(|_error| CallError::InvalidLimit(positive))?;
        if size > Semaphore::MAX_PERMITS {
            return Err(CallError::InvalidLimit(positive));
        }
        let mut semaphores = self
            .semaphores
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = semaphores
            .entry(server_id.to_owned())
            .or_insert_with(|| (size, Arc::new(Semaphore::new(size))));
        if entry.0 != size {
            *entry = (size, Arc::new(Semaphore::new(size)));
        }
        let selected = Arc::clone(&entry.1);
        drop(semaphores);
        Ok(Some(selected))
    }
}
