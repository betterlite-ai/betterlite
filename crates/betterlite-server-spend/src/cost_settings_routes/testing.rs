use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;

use super::port::ConfigOverlayPort;
use super::port::ConfigOverlayPortError;
use super::port::ConfigSnapshot;
use super::port::LitellmSettingUpdate;

const BLOCK_UNPRICED: &str = "block_requests_for_models_without_pricing";

// The routes' B8379/B8380 port with every call recorded, so a test names a reload or save failure and reads what was written and published.
pub struct FakeOverlayPort {
    pub database_connected: bool,
    pub store_model_in_db: bool,
    pub snapshot: ConfigSnapshot,
    pub reload_error: Option<ConfigOverlayPortError>,
    pub save_error: Option<ConfigOverlayPortError>,
    block_unpriced: AtomicBool,
    saved: Mutex<Vec<ConfigSnapshot>>,
    published: Mutex<Vec<LitellmSettingUpdate>>,
}

impl FakeOverlayPort {
    #[must_use]
    pub fn new(snapshot: ConfigSnapshot) -> Self {
        Self {
            database_connected: true,
            store_model_in_db: true,
            snapshot,
            reload_error: None,
            save_error: None,
            block_unpriced: AtomicBool::new(false),
            saved: Mutex::new(Vec::new()),
            published: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn without_database(mut self) -> Self {
        self.database_connected = false;
        self
    }

    #[must_use]
    pub fn without_storage(mut self) -> Self {
        self.store_model_in_db = false;
        self
    }

    #[must_use]
    pub fn with_block_unpriced(mut self, enabled: bool) -> Self {
        self.block_unpriced = AtomicBool::new(enabled);
        self
    }

    pub fn saved(&self) -> Vec<ConfigSnapshot> {
        let saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        saved.clone()
    }

    pub fn published(&self) -> Vec<LitellmSettingUpdate> {
        let published = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        published.clone()
    }
}

#[async_trait]
impl ConfigOverlayPort for FakeOverlayPort {
    fn database_connected(&self) -> bool {
        self.database_connected
    }

    fn store_model_in_db(&self) -> bool {
        self.store_model_in_db
    }

    fn block_unpriced(&self) -> bool {
        self.block_unpriced.load(Ordering::SeqCst)
    }

    async fn reload_config(&self) -> Result<ConfigSnapshot, ConfigOverlayPortError> {
        match self.reload_error {
            Some(error) => Err(error),
            None => Ok(self.snapshot.clone()),
        }
    }

    async fn save_config(&self, config: &mut ConfigSnapshot) -> Result<(), ConfigOverlayPortError> {
        if let Some(error) = self.save_error {
            return Err(error);
        }
        let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        saved.push(config.clone());
        Ok(())
    }

    fn publish_setting(&self, update: LitellmSettingUpdate) {
        if update.key == BLOCK_UNPRICED {
            if let JsonValue::Bool(enabled) = &update.value {
                self.block_unpriced.store(*enabled, Ordering::SeqCst);
            }
        }
        let mut published = self
            .published
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        published.push(update);
    }
}
