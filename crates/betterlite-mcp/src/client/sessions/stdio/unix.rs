use std::io;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use tokio::process as tokio_process;
use tokio::time::{Instant, sleep, timeout};
use tracing::warn;

use super::super::error::ExitFailure;
use super::{StdioServer, StdioStreams};

pub(super) type Child = tokio_process::Child;

const GROUP_POLL_INTERVAL: Duration = Duration::from_millis(10);

impl StdioServer {
    pub(super) fn start(&mut self) -> io::Result<()> {
        if self.child.is_some() {
            return Err(io::Error::other("the stdio server is already open"));
        }
        let mut environment = self.parameters.defaults.clone();
        environment.extend(self.parameters.env.clone());
        let mut child = tokio_process::Command::new(&self.parameters.command)
            .args(&self.parameters.args)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        self.stdin = child.stdin.take();
        self.stdout = child.stdout.take();
        self.child = Some(child);
        Ok(())
    }

    pub(super) fn take_streams(&mut self) -> io::Result<StdioStreams> {
        let Some(child) = self.child.as_ref() else {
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

    pub(super) async fn shutdown(mut self) -> Result<(), ExitFailure<io::Error>> {
        drop(self.stdin.take());
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let leader = child.id();
        let leader_reaped = timeout(self.shutdown.termination, child.wait())
            .await
            .is_ok();
        terminate_group(leader, &mut child, leader_reaped, self.shutdown.force_kill).await
    }
}

// A SIGTERM to the group gets the server and its children a window to flush before SIGKILL
async fn terminate_group(
    leader: Option<u32>,
    child: &mut Child,
    mut leader_reaped: bool,
    force_kill: Duration,
) -> Result<(), ExitFailure<io::Error>> {
    if signal_group(leader, Signal::TERM)? == GroupState::Gone {
        return Ok(());
    }
    let deadline = Instant::now()
        .checked_add(force_kill)
        .unwrap_or_else(Instant::now);
    while Instant::now() < deadline {
        if !leader_reaped {
            leader_reaped = child.try_wait().map_err(ExitFailure::from)?.is_some();
        }
        if !group_exists(leader) {
            return Ok(());
        }
        sleep(GROUP_POLL_INTERVAL).await;
    }
    signal_group_ignoring(leader, Signal::KILL);
    if !leader_reaped {
        child.wait().await.map_err(ExitFailure::from)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupState {
    Signalled,
    Gone,
}

fn signal_group(pid: Option<u32>, signal: Signal) -> Result<GroupState, ExitFailure<io::Error>> {
    let Some(leader) = to_pid(pid) else {
        return Ok(GroupState::Gone);
    };
    match kill_process_group(leader, signal) {
        Ok(()) => Ok(GroupState::Signalled),
        Err(Errno::SRCH) => Ok(GroupState::Gone),
        Err(Errno::PERM) => {
            warn!("the stdio server process group rejects {signal:?}; keeping the escalation");
            Ok(GroupState::Signalled)
        }
        Err(error) => Err(ExitFailure::Failure(Arc::new(io::Error::from(error)))),
    }
}

fn signal_group_ignoring(pid: Option<u32>, signal: Signal) {
    if let Some(leader) = to_pid(pid) {
        let _ignored = kill_process_group(leader, signal);
    }
}

// A zombie leader keeps the group visible to signal 0, so the leader is reaped during the wait
fn group_exists(pid: Option<u32>) -> bool {
    let Some(leader) = to_pid(pid) else {
        return false;
    };
    test_kill_process_group(leader) != Err(Errno::SRCH)
}

fn to_pid(pid: Option<u32>) -> Option<Pid> {
    pid.and_then(|raw| i32::try_from(raw).ok())
        .and_then(Pid::from_raw)
}

impl Drop for StdioServer {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_ref() {
            signal_group_ignoring(child.id(), Signal::KILL);
        }
    }
}
