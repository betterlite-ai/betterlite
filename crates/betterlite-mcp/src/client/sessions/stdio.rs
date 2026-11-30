use std::future::{Future, ready};
use std::io;
use std::time::Duration;

use tokio::process::{ChildStdin, ChildStdout};

use super::error::ExitFailure;
use super::transport::{StdioServerParameters, TransportContext};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use self::unix::Child;
#[cfg(windows)]
use self::windows::Child;

pub const PROCESS_TERMINATION_TIMEOUT: Duration = Duration::from_secs(2);
pub const FORCE_KILL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
pub struct StdioShutdown {
    pub termination: Duration,
    pub force_kill: Duration,
}

pub const SDK_SHUTDOWN: StdioShutdown = StdioShutdown {
    termination: PROCESS_TERMINATION_TIMEOUT,
    force_kill: FORCE_KILL_TIMEOUT,
};

pub struct StdioStreams {
    pub pid: u32,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

pub struct StdioServer {
    pub(super) parameters: StdioServerParameters,
    pub(super) shutdown: StdioShutdown,
    pub(super) child: Option<Child>,
    pub(super) stdin: Option<ChildStdin>,
    pub(super) stdout: Option<ChildStdout>,
}

// The server leads its own kill scope: a process group on Unix, a job object on Windows
pub enum StdioTransport {
    Server(Box<StdioServer>),
    Unsupported(&'static str),
}

impl TransportContext for StdioTransport {
    type Streams = StdioStreams;
    type Error = io::Error;

    fn enter(&mut self) -> impl Future<Output = Result<Self::Streams, io::Error>> + Send {
        let opened = match self {
            Self::Server(server) => server.start().and_then(|()| server.take_streams()),
            Self::Unsupported(name) => Err(unsupported(name)),
        };
        ready(opened)
    }

    fn exit(self) -> impl Future<Output = Result<(), ExitFailure<io::Error>>> + Send + 'static {
        let transport = self;
        async move {
            match transport {
                Self::Server(server) => server.shutdown().await,
                Self::Unsupported(_) => Ok(()),
            }
        }
    }
}

fn unsupported(name: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("the stdio runtime has no {name} transport"),
    )
}
