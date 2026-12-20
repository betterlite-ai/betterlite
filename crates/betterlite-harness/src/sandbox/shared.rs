mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::errors::HarnessError;
use crate::sandbox::{CompletedRun, Sandbox, SandboxCommand};

impl<T> Sandbox for Arc<T>
where
    T: Sandbox,
{
    type Process = T::Process;

    fn workdir(&self) -> &str {
        self.as_ref().workdir()
    }

    fn is_container(&self) -> bool {
        self.as_ref().is_container()
    }

    fn exec(
        &self,
        command: &SandboxCommand,
    ) -> impl Future<Output = Result<Self::Process, HarnessError>> + Send {
        self.as_ref().exec(command)
    }

    fn run(
        &self,
        command: &SandboxCommand,
        timeout: Duration,
        max_output_bytes: usize,
    ) -> impl Future<Output = Result<CompletedRun, HarnessError>> + Send {
        self.as_ref().run(command, timeout, max_output_bytes)
    }

    fn read(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> impl Future<Output = Result<Vec<u8>, HarnessError>> + Send {
        self.as_ref().read(path, max_bytes)
    }

    fn write(
        &self,
        path: &str,
        data: &[u8],
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        self.as_ref().write(path, data)
    }

    fn host_url(&self, port: u16) -> String {
        self.as_ref().host_url(port)
    }

    fn which(
        &self,
        binary: &str,
    ) -> impl Future<Output = Result<Option<String>, HarnessError>> + Send {
        self.as_ref().which(binary)
    }

    fn snapshot(
        &self,
    ) -> impl Future<Output = Result<BTreeMap<String, String>, HarnessError>> + Send {
        self.as_ref().snapshot()
    }

    fn tempdir(&self) -> impl Future<Output = Result<String, HarnessError>> + Send {
        self.as_ref().tempdir()
    }

    fn close(&self) -> impl Future<Output = Result<(), HarnessError>> + Send {
        self.as_ref().close()
    }
}
