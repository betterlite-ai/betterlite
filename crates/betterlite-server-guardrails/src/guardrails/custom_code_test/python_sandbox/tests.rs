#![cfg(test)]

use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_guardrails::custom_code::runtime::{LoadFailure, RuntimeFailure};
use betterlite_guardrails::custom_code_execution::execution::error::SandboxError;
use betterlite_guardrails::custom_code_execution::python_host::PythonModuleHost;
use betterlite_guardrails::custom_code_execution::python_host::source::{
    InterpreterSource, InterpreterUnavailable,
};
use betterlite_guardrails::custom_code_execution::sandbox::globals::build_sandbox_globals;
use betterlite_guardrails::custom_code_execution::sandbox::{DEFAULT_FILENAME, compile_sandboxed};
use betterlite_guardrails::primitives::call::Primitives;
use betterlite_guardrails::primitives::http::transport::{
    HttpReply, OutboundHttp, OutboundRequest, TransportFailure, ValidatedDestination,
};
use betterlite_pyhost::host::PythonHost;

use super::super::run::SandboxHost as _;

const ALLOW_SOURCE: &str =
    "def apply_guardrail(inputs, request_data, input_type):\n    return allow()\n";

struct MissingInterpreter;

impl InterpreterSource for MissingInterpreter {
    fn interpreter(&self) -> Result<PythonHost, InterpreterUnavailable> {
        Err(InterpreterUnavailable {
            message: "no interpreter for the sandbox host test".to_owned(),
        })
    }
}

struct UnusedHttp;

impl OutboundHttp for UnusedHttp {
    fn user_url_validation(&self) -> bool {
        false
    }

    fn validate_url(
        &self,
        _url: &str,
    ) -> impl Future<Output = Result<ValidatedDestination, TransportFailure>> + Send {
        ready(Err(TransportFailure::Failed {
            message: "the sandbox host test makes no HTTP call".to_owned(),
        }))
    }

    fn safe_get(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<HttpReply, TransportFailure>> + Send {
        ready(Err(TransportFailure::Failed {
            message: "the sandbox host test makes no HTTP call".to_owned(),
        }))
    }

    fn send(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<HttpReply, TransportFailure>> + Send {
        ready(Err(TransportFailure::Failed {
            message: "the sandbox host test makes no HTTP call".to_owned(),
        }))
    }
}

#[test]
fn sandbox_host_load_forwards_to_the_module_host() {
    let primitives = Arc::new(Primitives::new(UnusedHttp).unwrap());
    let host = PythonModuleHost::new(MissingInterpreter, primitives);
    let program = compile_sandboxed(ALLOW_SOURCE, DEFAULT_FILENAME).unwrap();
    let result = host.load(&program, &build_sandbox_globals());
    let Err(SandboxError::Failed(LoadFailure::Runtime(RuntimeFailure { message }))) = result else {
        panic!("expected the module host's interpreter failure");
    };
    assert_eq!(
        message,
        "the Python interpreter is unavailable: no interpreter for the sandbox host test"
    );
}
