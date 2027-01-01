use reqwest::blocking::Client;
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::OracleError;
use crate::http;
use crate::http::capture_billing::{ADMIN_KEY_VARIABLE, MODE_VARIABLE, STARTUP_HOOKS_VARIABLE};
pub(crate) mod release_fixture;

pub(crate) struct Gateway {
    pub(crate) child: Child,
    pub(crate) base_url: String,
    pub(crate) log_path: PathBuf,
}

pub(crate) struct GatewaySpec {
    pub(crate) command: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) port: u16,
    pub(crate) log_path: PathBuf,
}

impl Gateway {
    pub(crate) fn start(spec: GatewaySpec) -> Result<Self, OracleError> {
        let (log, stderr) = File::create(&spec.log_path)
            .and_then(|log| Ok((log.try_clone()?, log)))
            .map_err(|source| OracleError::ProcessLog {
                path: spec.log_path.clone(),
                source,
            })?;
        #[cfg(unix)]
        let mut process = {
            let mut process = Command::new("setpriv");
            process
                .args(["--pdeathsig", "KILL", "--"])
                .arg(&spec.command);
            process
        };
        #[cfg(not(unix))]
        let mut process = Command::new(&spec.command);
        process
            .args(spec.args)
            .current_dir(spec.cwd)
            // Only a case may supply billing credentials, recording mode, startup hooks or the Teams webhook.
            .env_remove(ADMIN_KEY_VARIABLE)
            .env_remove(MODE_VARIABLE)
            .env_remove(STARTUP_HOOKS_VARIABLE)
            .env_remove("MS_TEAMS_WEBHOOK_URL")
            .envs(spec.env)
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr));
        let child = process.spawn().map_err(OracleError::ProcessSpawn)?;
        Ok(Self {
            child,
            base_url: format!("http://127.0.0.1:{}", spec.port),
            log_path: spec.log_path,
        })
    }

    pub(crate) fn wait_ready(&mut self, client: &Client) -> Result<(), OracleError> {
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(120))
            .ok_or(OracleError::ProcessTimeout)?;
        let status = loop {
            if Instant::now().checked_duration_since(deadline).is_some() {
                return Err(OracleError::ProcessTimeout);
            }
            if let Some(status) = self.child.try_wait().map_err(OracleError::ProcessStop)? {
                break status;
            }
            match http::ready(client, &self.base_url) {
                Ok(true) => return Ok(()),
                Ok(false) | Err(OracleError::HttpIo(_)) => {}
                Err(OracleError::HttpRequest(error))
                    if error.is_connect() || error.is_timeout() => {}
                Err(error) => {
                    return Err(OracleError::ProcessReady {
                        source: Box::new(error),
                    });
                }
            }
            thread::park_timeout(Duration::from_millis(250));
        };
        let text =
            fs::read_to_string(&self.log_path).map_err(|source| OracleError::ProcessLog {
                path: self.log_path.clone(),
                source,
            })?;
        // the log is in a temporary folder that CI does not keep, so the error carries its last lines
        let skipped = text.lines().count().saturating_sub(40);
        let log = text.lines().skip(skipped).collect::<Vec<_>>().join("\n");
        Err(OracleError::ProcessExited { status, log })
    }

    pub(crate) fn stop(&mut self) -> Result<(), OracleError> {
        if self
            .child
            .try_wait()
            .map_err(OracleError::ProcessStop)?
            .is_none()
        {
            self.child.kill().map_err(OracleError::ProcessStop)?;
        }
        self.child.wait().map_err(OracleError::ProcessStop)?;
        Ok(())
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _stopped = self.stop();
    }
}
