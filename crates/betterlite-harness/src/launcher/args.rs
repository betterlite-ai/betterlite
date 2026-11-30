use std::path::PathBuf;

use crate::agent_api::args::StateInput;
use crate::session::SessionParameters;
use crate::session::routing::ProxySettings;
use crate::types::Harness;

pub struct LaunchArgs<S> {
    pub harness: Harness,
    pub sandbox: S,
    pub parameters: SessionParameters,
    pub proxy: ProxySettings,
    pub directory: PathBuf,
}

pub struct ResumeLaunch<S> {
    pub state: StateInput,
    pub sandbox: S,
    pub parameters: SessionParameters,
    pub proxy: ProxySettings,
    pub directory: PathBuf,
}
