use std::env;
use std::fs::File;
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;

use secrecy::{ExposeSecret as _, SecretString};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

mod credentials;
mod tests;

pub const ENDPOINT_ENV: &str = "LITELLM_BILLING_METRICS_ENDPOINT";
pub const CLIENT_CERT_ENV: &str = "LITELLM_BILLING_METRICS_CLIENT_CERT";
pub const CLIENT_KEY_ENV: &str = "LITELLM_BILLING_METRICS_CLIENT_KEY";
pub const CA_CERT_ENV: &str = "LITELLM_BILLING_METRICS_CA_CERT";
pub const EXPORT_INTERVAL_ENV: &str = "LITELLM_BILLING_METRICS_EXPORT_INTERVAL_MS";
pub const DEFAULT_EXPORT_INTERVAL_MS: i64 = 60_000;
pub const METRICS_PATH: &str = "/v1/metrics";
// Python's tempfile.gettempdir tries these, in this order, before the platform defaults
const TEMP_ROOT_ENV: [&str; 3] = ["TMPDIR", "TEMP", "TMP"];
// tempfile._candidate_tempdir_list appends these platform defaults, then the current directory
#[cfg(unix)]
const TEMP_ROOT_DEFAULTS: [&str; 3] = ["/tmp", "/var/tmp", "/usr/tmp"];
// the Windows defaults keep expanduser's and expandvars' forms, which convert expands with the real environment
#[cfg(windows)]
const TEMP_ROOT_DEFAULTS: [&str; 6] = [
    r"~\AppData\Local\Temp",
    r"%SYSTEMROOT%\Temp",
    r"c:\temp",
    r"c:\tmp",
    r"\temp",
    r"\tmp",
];

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    // A skipped marker keeps this environment-only section a YAML mapping.
    #[serde(skip)]
    _environment: (),
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub endpoint: Option<String>,
    pub client_cert: Option<String>,
    pub client_key: Option<SecretString>,
    pub ca_cert: Option<String>,
    // LiteLLM keeps any integer here and lets the exporter reject zero and negative values
    pub export_interval_ms: i64,
    // ordered like tempfile.gettempdir's candidate list: usable env vars, then platform defaults, then cwd
    pub temp_root_candidates: Vec<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            endpoint: None,
            client_cert: None,
            client_key: None,
            ca_cert: None,
            export_interval_ms: DEFAULT_EXPORT_INTERVAL_MS,
            temp_root_candidates: default_temp_root_candidates(),
        }
    }
}

fn default_temp_root_candidates() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = TEMP_ROOT_DEFAULTS.into_iter().map(PathBuf::from).collect();
    candidates.push(env::current_dir().unwrap_or_else(|_source| PathBuf::from(".")));
    candidates
}

// tempfile expands the first two defaults with os.path.expanduser and os.path.expandvars when it builds the list
#[cfg(windows)]
#[cfg_attr(test, mutants::skip)]
fn expand_windows_defaults<L: EnvironmentLookup>(
    candidates: Vec<PathBuf>,
    lookup: &L,
) -> Vec<PathBuf> {
    candidates
        .into_iter()
        .enumerate()
        .map(|(index, candidate)| match index {
            0 => expand_user(&candidate, lookup),
            1 => expand_system_root(&candidate, lookup),
            _ => candidate,
        })
        .collect()
}

#[cfg(windows)]
#[cfg_attr(test, mutants::skip)]
fn expand_user<L: EnvironmentLookup>(candidate: &Path, lookup: &L) -> PathBuf {
    let Some(rest) = candidate.to_str().and_then(|text| text.strip_prefix('~')) else {
        return candidate.to_path_buf();
    };
    let home = match lookup.lookup("USERPROFILE") {
        Some(profile) => profile,
        None => {
            let Some(path) = lookup.lookup("HOMEPATH") else {
                return candidate.to_path_buf();
            };
            let drive = lookup.lookup("HOMEDRIVE").unwrap_or_default();
            format!("{drive}{path}")
        }
    };
    PathBuf::from(format!("{home}{rest}"))
}

#[cfg(windows)]
#[cfg_attr(test, mutants::skip)]
fn expand_system_root<L: EnvironmentLookup>(candidate: &Path, lookup: &L) -> PathBuf {
    let Some(rest) = candidate
        .to_str()
        .and_then(|text| text.strip_prefix("%SYSTEMROOT%"))
    else {
        return candidate.to_path_buf();
    };
    let Some(root) = lookup.lookup("SYSTEMROOT") else {
        return candidate.to_path_buf();
    };
    PathBuf::from(format!("{root}{rest}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metering {
    pub endpoint: String,
    pub client_cert: PathBuf,
    pub client_key: PathBuf,
    pub ca_cert: Option<PathBuf>,
    pub export_interval_ms: i64,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let present = |name: &str| lookup.lookup(name).filter(|value| !value.is_empty());
        let mut temp_root_candidates: Vec<PathBuf> = TEMP_ROOT_ENV
            .into_iter()
            .filter_map(present)
            .map(PathBuf::from)
            .collect();
        #[cfg(windows)]
        let defaults = expand_windows_defaults(default_temp_root_candidates(), lookup);
        #[cfg(not(windows))]
        let defaults = default_temp_root_candidates();
        temp_root_candidates.extend(defaults);
        Ok(Settings {
            endpoint: present(ENDPOINT_ENV),
            client_cert: present(CLIENT_CERT_ENV),
            client_key: present(CLIENT_KEY_ENV).map(SecretString::from),
            ca_cert: present(CA_CERT_ENV),
            export_interval_ms: betterlite_env::number::<i64>(
                EXPORT_INTERVAL_ENV,
                &lookup.lookup(EXPORT_INTERVAL_ENV).unwrap_or_default(),
            )?
            .unwrap_or(DEFAULT_EXPORT_INTERVAL_MS),
            temp_root_candidates,
        })
    }
}

impl Settings {
    #[must_use]
    pub fn resolve(&self) -> Option<Metering> {
        let (Some(endpoint), Some(client_cert), Some(client_key)) =
            (&self.endpoint, &self.client_cert, &self.client_key)
        else {
            let missing: Vec<&str> = [
                (ENDPOINT_ENV, self.endpoint.is_none()),
                (CLIENT_CERT_ENV, self.client_cert.is_none()),
                (CLIENT_KEY_ENV, self.client_key.is_none()),
            ]
            .into_iter()
            .filter_map(|(variable, absent)| absent.then_some(variable))
            .collect();
            tracing::warn!(
                "Billing metrics disabled: licensed deployment missing config ({})",
                missing.join(", ")
            );
            return None;
        };
        let paths = self.credential_paths(client_cert, client_key)?;
        Some(Metering {
            endpoint: metrics_endpoint(endpoint),
            client_cert: paths.client_cert,
            client_key: paths.client_key,
            ca_cert: paths.ca_cert,
            export_interval_ms: self.export_interval_ms,
        })
    }

    fn credential_paths(
        &self,
        client_cert: &str,
        client_key: &SecretString,
    ) -> Option<credentials::CredentialPaths> {
        let paths = match credentials::resolve_paths(
            &self.temp_root_candidates,
            client_cert,
            client_key.expose_secret(),
            self.ca_cert.as_deref(),
        ) {
            Ok(paths) => paths,
            Err(error) => {
                tracing::warn!("Billing metrics disabled: {error}");
                return None;
            }
        };
        let unreadable: Vec<&str> = [
            (CLIENT_CERT_ENV, Some(&paths.client_cert)),
            (CLIENT_KEY_ENV, Some(&paths.client_key)),
            (CA_CERT_ENV, paths.ca_cert.as_ref()),
        ]
        .into_iter()
        .filter_map(|(variable, path)| {
            path.filter(|candidate| !(candidate.is_file() && File::open(candidate).is_ok()))
                .map(|_unreadable| variable)
        })
        .collect();
        if !unreadable.is_empty() {
            tracing::warn!(
                "Billing metrics disabled: {} did not resolve to a readable certificate file. Set each to a file path, or to inline PEM content beginning with '{}'.",
                unreadable.join(", "),
                credentials::PEM_PREFIX
            );
            return None;
        }
        Some(paths)
    }
}

fn metrics_endpoint(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.ends_with(METRICS_PATH) {
        trimmed.to_owned()
    } else {
        format!("{trimmed}{METRICS_PATH}")
    }
}
