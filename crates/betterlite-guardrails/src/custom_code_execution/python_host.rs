mod call;
mod coroutine;
mod error;
mod globals;
mod guards;
mod policy;
mod primitives;
mod runtime;
mod source;

pub use source::{InterpreterSource, InterpreterUnavailable};

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_pyhost::optional_library::OptionalLibrary;
use pyo3::types::{PyAnyMethods as _, PyDict, PyDictMethods as _};
use pyo3::{Bound, Py, PyAny, Python};

use crate::custom_code::runtime::{
    CallArguments, CallOutput, LoadFailure, LoadedModule, ModuleHost, RuntimeFailure,
    input_type_name,
};
use crate::custom_code_execution::execution::error::SandboxError;
use crate::custom_code_execution::sandbox::CompiledProgram;
use crate::custom_code_execution::sandbox::globals::SandboxGlobals;
use crate::primitives::call::Primitives;
use crate::primitives::http::transport::OutboundHttp;

use call::{Invocation, invoke};
use error::{Raised, guard_load, guard_operation, python};
use globals::build_globals;
use primitives::{PrimitiveCaller, PrimitivesCaller};
use runtime::{Runtime, build_runtime};

pub struct PythonModuleHost<T: OutboundHttp> {
    source: Arc<dyn InterpreterSource>,
    primitives: Arc<Primitives<T>>,
    library: OptionalLibrary,
    runtime: Mutex<Option<Arc<Runtime>>>,
}

pub struct PythonModule {
    runtime: Arc<Runtime>,
    apply_guardrail: Py<PyAny>,
}

enum LoadStage {
    Missing,
    NotCallable,
    Ready(Py<PyAny>),
}

impl<T> PythonModuleHost<T>
where
    T: OutboundHttp + Send + 'static,
{
    #[must_use]
    pub fn new<S>(source: S, primitives: Arc<Primitives<T>>) -> Self
    where
        S: InterpreterSource + 'static,
    {
        Self {
            source: Arc::new(source),
            primitives,
            library: OptionalLibrary::default(),
            runtime: Mutex::new(None),
        }
    }

    pub fn load_module(
        &self,
        program: &CompiledProgram,
        globals: &SandboxGlobals,
    ) -> Result<PythonModule, SandboxError<LoadFailure>> {
        let runtime = self.runtime()?;
        let stage = guard_load(|| load_stage(&runtime, program, globals))?;
        match stage {
            LoadStage::Missing => Err(SandboxError::Failed(LoadFailure::MissingFunction)),
            LoadStage::NotCallable => Err(SandboxError::Failed(LoadFailure::NotCallable)),
            LoadStage::Ready(apply_guardrail) => Ok(PythonModule {
                runtime,
                apply_guardrail,
            }),
        }
    }

    fn runtime(&self) -> Result<Arc<Runtime>, SandboxError<LoadFailure>> {
        let mut stored = self.lock_runtime();
        if let Some(runtime) = stored.as_ref() {
            return Ok(Arc::clone(runtime));
        }
        let primitive_caller: Arc<dyn PrimitiveCaller> = Arc::new(PrimitivesCaller {
            primitives: Arc::clone(&self.primitives),
        });
        let built = Arc::new(guard_load(|| {
            build_runtime(self.source.as_ref(), &self.library, primitive_caller)
        })?);
        *stored = Some(Arc::clone(&built));
        Ok(built)
    }

    fn lock_runtime(&self) -> MutexGuard<'_, Option<Arc<Runtime>>> {
        self.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T> ModuleHost for PythonModuleHost<T>
where
    T: OutboundHttp + Send + 'static,
{
    fn load(
        &self,
        program: &CompiledProgram,
        globals: &SandboxGlobals,
    ) -> Result<Box<dyn LoadedModule>, SandboxError<LoadFailure>> {
        let module = self.load_module(program, globals)?;
        let loaded: Box<dyn LoadedModule> = Box::new(module);
        Ok(loaded)
    }
}

impl PythonModule {
    pub fn call_text(
        &self,
        inputs: GuardrailValue,
        request_data: GuardrailValue,
        input_type: &str,
    ) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
        let invocation = guard_operation(|| {
            invoke(
                &self.runtime,
                &self.apply_guardrail,
                inputs,
                request_data,
                input_type,
            )
        })?;
        match invocation {
            Invocation::Value(value) => Ok(CallOutput::Value(value)),
            Invocation::Pending(pending) => Ok(CallOutput::Pending(pending)),
        }
    }
}

impl LoadedModule for PythonModule {
    fn call(&self, arguments: CallArguments) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
        let CallArguments {
            inputs,
            request_data,
            input_type,
        } = arguments;
        self.call_text(inputs, request_data, input_type_name(input_type))
    }
}

fn load_stage(
    runtime: &Runtime,
    program: &CompiledProgram,
    globals: &SandboxGlobals,
) -> Result<LoadStage, Raised> {
    runtime.host.attach(|py| -> Result<LoadStage, Raised> {
        let namespace = build_globals(py, runtime, globals)?;
        let code = compile_program(py, runtime, program)?;
        let exec = python(
            py,
            &runtime.interrupted,
            runtime.builtins.bind(py).getattr("exec"),
        )?;
        drop(python(
            py,
            &runtime.interrupted,
            exec.call1((&code, &namespace)),
        )?);
        let lookup = python(
            py,
            &runtime.interrupted,
            namespace.get_item("apply_guardrail"),
        )?;
        let Some(function) = lookup else {
            return Ok(LoadStage::Missing);
        };
        if !function.is_callable() {
            return Ok(LoadStage::NotCallable);
        }
        Ok(LoadStage::Ready(function.unbind()))
    })
}

fn compile_program<'py>(
    py: Python<'py>,
    runtime: &Runtime,
    program: &CompiledProgram,
) -> Result<Bound<'py, PyAny>, Raised> {
    let kwargs = PyDict::new(py);
    python(
        py,
        &runtime.interrupted,
        kwargs.set_item("policy", runtime.policy.bind(py)),
    )?;
    let arguments = (program.original.as_str(), program.filename.as_str(), "exec");
    python(
        py,
        &runtime.interrupted,
        runtime
            .library
            .compile_restricted
            .bind(py)
            .call(arguments, Some(&kwargs)),
    )
}

#[cfg(test)]
mod tests;
