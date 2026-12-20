use std::path::PathBuf;

use crate::session::SessionParameters;
use crate::session::routing::ProxySettings;
use crate::state::State;
use crate::types::Harness;

pub struct SessionArgs<S, H, E> {
    pub harness: Harness,
    pub sandbox: S,
    pub parameters: SessionParameters,
    pub proxy: ProxySettings,
    pub directory: PathBuf,
    pub handler: H,
    pub endpoints: E,
}

pub struct RunArgs<S, H, E> {
    pub prompt: String,
    pub session: SessionArgs<S, H, E>,
}

pub struct ResumeArgs<S, H, E> {
    pub state: StateInput,
    pub sandbox: S,
    pub parameters: SessionParameters,
    pub proxy: ProxySettings,
    pub directory: PathBuf,
    pub handler: H,
    pub endpoints: E,
}

// Boxed so the two variants stay the same size; callers build it through From
pub enum StateInput {
    State(Box<State>),
    Bytes(Vec<u8>),
}

impl From<State> for StateInput {
    fn from(state: State) -> Self {
        Self::State(Box::new(state))
    }
}

impl From<Vec<u8>> for StateInput {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Bytes(bytes)
    }
}
