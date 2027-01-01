use std::sync::{Arc, Mutex, PoisonError};

use crate::source::CatalogSnapshot;

// a value a reader builds from the cost map once per reload: kept while the snapshot stays, rebuilt after a swap
#[derive(Debug)]
pub struct CatalogDerived<T> {
    last: Mutex<Option<Derived<T>>>,
}

#[derive(Debug)]
struct Derived<T> {
    snapshot: Arc<CatalogSnapshot>,
    value: Arc<T>,
}

impl<T> Default for CatalogDerived<T> {
    fn default() -> Self {
        Self {
            last: Mutex::new(None),
        }
    }
}

impl<T> CatalogDerived<T> {
    // the builder gets the previous value, so a reader can fold the new map into it or ignore it like cache_clear
    pub fn get<F>(&self, snapshot: &Arc<CatalogSnapshot>, build: F) -> Arc<T>
    where
        F: FnOnce(&CatalogSnapshot, Option<&T>) -> T,
    {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kept) = last.as_ref()
            && Arc::ptr_eq(&kept.snapshot, snapshot)
        {
            return Arc::clone(&kept.value);
        }
        let previous = last.as_ref().map(|kept| kept.value.as_ref());
        let value = Arc::new(build(snapshot, previous));
        *last = Some(Derived {
            snapshot: Arc::clone(snapshot),
            value: Arc::clone(&value),
        });
        value
    }
}

mod tests;
