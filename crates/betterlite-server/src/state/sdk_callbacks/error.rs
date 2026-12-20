use thiserror::Error;

#[derive(Debug, Error)]
pub enum SdkCallbackError {
    #[error("the SDK callback list lock is poisoned")]
    Poisoned,
}
