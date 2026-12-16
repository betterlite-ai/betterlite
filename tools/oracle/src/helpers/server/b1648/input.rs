use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use serde::Deserialize;

// The case input mirrors tools/oracle/helpers/b1648/fixtures/records.py's TypedDicts.
#[derive(Deserialize)]
pub(crate) struct Input {
    pub(crate) steps: Vec<Step>,
    #[serde(default)]
    pub(crate) environment: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) stored: Option<Stored>,
    #[serde(default)]
    pub(crate) manager: Option<KeyManagementSystem>,
    #[serde(default = "default_database")]
    pub(crate) database: bool,
    #[serde(default)]
    pub(crate) auth_status: Option<u16>,
    #[serde(default)]
    pub(crate) whoami_status: Option<u16>,
}

#[derive(Deserialize)]
pub(crate) struct Step {
    pub(crate) method: Method,
    #[serde(default)]
    pub(crate) probe: bool,
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) role: Option<RoleName>,
    #[serde(default)]
    pub(crate) auth_status: Option<u16>,
    #[serde(default)]
    pub(crate) whoami_status: Option<u16>,
}

#[derive(Deserialize)]
pub(crate) struct Stored {
    pub(crate) config_value: JsonValue,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum Method {
    Get,
    Post,
    Delete,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RoleName {
    Admin,
    Viewer,
    Member,
}

const fn default_database() -> bool {
    true
}
