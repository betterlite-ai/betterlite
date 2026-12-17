use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use betterlite_http::health_probe::HealthTransport;
use betterlite_server_ops::collector::server::SpendEventHandler;
use rand::rngs::StdRng;

use crate::diagnostic_commands::ProcessLauncher;
use crate::lifespan::ports::{ProxyServe, ShutdownSteps, StartupSteps};
use crate::startup_input::PortProber;

pub mod ports;

use ports::{
    BackendLauncher, DatabaseStartupFactory, KmsDecryptor, LifespanRunner, MetricsProcess,
    TokenAuthApplier, XaiLogin,
};

#[derive(Clone)]
pub struct SharedWriter {
    inner: Arc<Mutex<Box<dyn Write + Send + Sync>>>,
}

impl SharedWriter {
    #[must_use]
    pub fn new(writer: Box<dyn Write + Send + Sync>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(writer)),
        }
    }
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut writer = self
            .inner
            .lock()
            .map_err(|_error| io::Error::other("the CLI output lock is poisoned"))?;
        writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut writer = self
            .inner
            .lock()
            .map_err(|_error| io::Error::other("the CLI output lock is poisoned"))?;
        writer.flush()
    }
}

#[derive(Clone, Default)]
pub struct OutputBuffer {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl OutputBuffer {
    #[must_use]
    pub fn text(&self) -> String {
        let Ok(bytes) = self.bytes.lock() else {
            return String::new();
        };
        String::from_utf8(bytes.clone()).unwrap_or_default()
    }
}

impl Write for OutputBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Ok(mut bytes) = self.bytes.lock() else {
            return Err(io::Error::other("the CLI output lock is poisoned"));
        };
        bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct CliIo {
    pub output: SharedWriter,
    pub stderr: SharedWriter,
}

impl CliIo {
    #[must_use]
    pub fn new(output: Box<dyn Write + Send + Sync>, stderr: Box<dyn Write + Send + Sync>) -> Self {
        Self {
            output: SharedWriter::new(output),
            stderr: SharedWriter::new(stderr),
        }
    }

    #[must_use]
    pub fn buffered() -> (Self, OutputBuffer, OutputBuffer) {
        let output = OutputBuffer::default();
        let stderr = OutputBuffer::default();
        let io = Self::new(Box::new(output.clone()), Box::new(stderr.clone()));
        (io, output, stderr)
    }
}

// Everything run_server reaches outside the process; a CLI caller installs the production parts
#[derive(Default)]
pub struct CliParts {
    pub health: Option<Arc<dyn HealthTransport + Send + Sync>>,
    pub processes: Option<Arc<dyn ProcessLauncher + Send + Sync>>,
    pub prober: Option<Arc<dyn PortProber + Send + Sync>>,
    pub random: Option<Arc<Mutex<StdRng>>>,
    pub xai_login: Option<Arc<dyn XaiLogin>>,
    pub kms: Option<Arc<dyn KmsDecryptor>>,
    pub tokens: Option<Arc<dyn TokenAuthApplier>>,
    pub database: Option<Arc<dyn DatabaseStartupFactory>>,
    pub metrics: Option<Arc<dyn MetricsProcess>>,
    pub backends: Option<Arc<dyn BackendLauncher>>,
    pub lifespan: Option<Arc<dyn LifespanRunner>>,
    pub startup: Option<Arc<dyn StartupSteps>>,
    pub shutdown: Option<Arc<dyn ShutdownSteps>>,
    pub serve: Option<Arc<dyn ProxyServe>>,
    pub collector_handler: Option<Arc<dyn SpendEventHandler>>,
}

pub(crate) struct Ports<'run> {
    pub(crate) io: &'run CliIo,
    pub(crate) parts: &'run CliParts,
}
