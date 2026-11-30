use std::collections::BTreeMap;
use std::env::current_dir;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;

use process_wrap::tokio::{ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop};
use tokio::time::timeout;
use tracing::warn;
use which::which_in;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use super::super::error::ExitFailure;
use super::{StdioServer, StdioStreams};

pub(super) type Child = Box<dyn ChildWrapper>;

// shutil.which falls back to os.defpath when PATH is unset
const DEFAULT_SEARCH_PATH: &str = r".;C:\bin";
// get_windows_executable_command tries the bare name, then these extensions in this order
const RESOLUTION_SUFFIXES: [&str; 5] = ["", ".cmd", ".bat", ".exe", ".ps1"];

impl StdioServer {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn start(&mut self) -> io::Result<()> {
        if self.child.is_some() {
            return Err(io::Error::other("the stdio server is already open"));
        }
        let mut environment = self.parameters.defaults.clone();
        environment.extend(self.parameters.env.clone());
        let executable = resolve_executable(&self.parameters.command, &self.parameters.defaults);
        let mut command = CommandWrap::with_new(&executable, |command| {
            command
                .args(&self.parameters.args)
                .env_clear()
                .envs(environment)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
        });
        command.wrap(CreationFlags(CREATE_NO_WINDOW));
        command.wrap(JobObject);
        command.wrap(KillOnDrop);
        let mut child = command.spawn()?;
        self.stdin = child.stdin().take();
        self.stdout = child.stdout().take();
        self.child = Some(child);
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) fn take_streams(&mut self) -> io::Result<StdioStreams> {
        let Some(child) = self.child.as_mut() else {
            return Err(io::Error::other("the stdio server is not open"));
        };
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("the stdio server has no process id"))?;
        let stdin = self
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("the stdio server has no stdin pipe"))?;
        let stdout = self
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("the stdio server has no stdout pipe"))?;
        Ok(StdioStreams { pid, stdin, stdout })
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn shutdown(mut self) -> Result<(), ExitFailure<io::Error>> {
        drop(self.stdin.take());
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        match timeout(self.shutdown.termination, child.wait()).await {
            Ok(Ok(_status)) => return Ok(()),
            Ok(Err(source)) => return Err(ExitFailure::from(source)),
            Err(_elapsed) => {}
        }
        // the SDK hard-kills the whole job once the stdin-close grace period runs out
        child.start_kill().map_err(ExitFailure::from)?;
        match timeout(self.shutdown.force_kill, child.wait()).await {
            Ok(Ok(_status)) => Ok(()),
            Ok(Err(source)) => Err(ExitFailure::from(source)),
            Err(_elapsed) => {
                warn!("the stdio server is still alive after the job kill; abandoning it");
                Ok(())
            }
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn resolve_executable(command: &str, defaults: &BTreeMap<String, String>) -> PathBuf {
    let search_path = if let Some(path) = defaults.get("PATH") {
        OsString::from(path.as_str())
    } else {
        OsString::from(DEFAULT_SEARCH_PATH)
    };
    let cwd = current_dir().unwrap_or_else(|_source| PathBuf::from("."));
    for suffix in RESOLUTION_SUFFIXES {
        let candidate = format!("{command}{suffix}");
        if let Ok(found) = which_in(candidate, Some(&search_path), &cwd) {
            return found;
        }
    }
    PathBuf::from(command)
}

impl Drop for StdioServer {
    #[cfg_attr(test, mutants::skip)]
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ignored = child.start_kill();
        }
    }
}
