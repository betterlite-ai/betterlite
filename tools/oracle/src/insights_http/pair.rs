#![cfg(test)]

use std::collections::BTreeMap;
use std::path::Path;

use tempfile::{TempDir, tempdir};

use super::error::InsightsHttpError;
use crate::cli::Options;
use crate::gateway::{self, GatewayInput};
use crate::process::Gateway;

// edited test shards run the oracle without building the gateway, so a live pair test looks for it first
pub(crate) const GATEWAY_BINARY: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/debug/betterlite");

pub(crate) struct PeerInput<'input> {
    pub(crate) config_path: &'input Path,
    pub(crate) env: &'input BTreeMap<String, String>,
}

// fields drop in this order, so both processes are gone before their artifact folders are removed
pub(crate) struct ProxyPair {
    pub(crate) litellm: Gateway,
    pub(crate) betterlite: Gateway,
    pub(crate) litellm_dir: TempDir,
    pub(crate) betterlite_dir: TempDir,
}

impl ProxyPair {
    pub(crate) fn start(
        litellm: &PeerInput<'_>,
        betterlite: &PeerInput<'_>,
    ) -> Result<Self, InsightsHttpError> {
        let options = Options {
            self_check: false,
            paths: Vec::new(),
        };
        let litellm_dir = tempdir().map_err(InsightsHttpError::Io)?;
        let betterlite_dir = tempdir().map_err(InsightsHttpError::Io)?;
        // each input drops after its start call so the folders can move into the pair, and insights peers stage no dashboard fixture for its Drop to clean
        let litellm_gateway = gateway::start(
            &GatewayInput {
                options: &options,
                group_dir: litellm_dir.path(),
                config_path: litellm.config_path,
                case_env: litellm.env,
            },
            true,
        )
        .map_err(|source| InsightsHttpError::Startup(Box::new(source)))?;
        // a betterlite that fails to start drops the running LiteLLM gateway, and its Drop stops the process
        let betterlite_gateway = gateway::start(
            &GatewayInput {
                options: &options,
                group_dir: betterlite_dir.path(),
                config_path: betterlite.config_path,
                case_env: betterlite.env,
            },
            false,
        )
        .map_err(|source| InsightsHttpError::Startup(Box::new(source)))?;
        Ok(Self {
            litellm: litellm_gateway,
            betterlite: betterlite_gateway,
            litellm_dir,
            betterlite_dir,
        })
    }
}
