#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::future::{Future, ready};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_pyhost::host::{DEFAULT_SHUTDOWN_GRACE, HostConfig, PythonHost};
use pyo3::Python;
use pyo3::types::{PyAnyMethods as _, PyDict, PyDictMethods as _};

use crate::custom_code::runtime::{
    CallArguments, CallOutput, LoadFailure, ModuleHost, PendingCall, RuntimeFailure,
};
use crate::custom_code_execution::deadline;
use crate::custom_code_execution::execution::error::{ExitKind, SandboxError};
use crate::custom_code_execution::gate::InterruptGate;
use crate::custom_code_execution::sandbox::globals::build_sandbox_globals;
use crate::custom_code_execution::sandbox::{CompiledProgram, DEFAULT_FILENAME, compile_sandboxed};
use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::primitives::call::Primitives;
use crate::primitives::http::transport::{
    HttpReply, OutboundHttp, OutboundRequest, TransportFailure, ValidatedDestination,
};

use super::source::{InterpreterSource, InterpreterUnavailable};
use super::{PythonModule, PythonModuleHost};

static PYTHON_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
enum ReplyMode {
    Json,
    Delayed,
    Panic,
}

struct FakeReplyFuture {
    mode: ReplyMode,
    polled: bool,
}

impl FakeReplyFuture {
    fn reply() -> HttpReply {
        HttpReply {
            status: 200,
            headers: Vec::new(),
            body: r#"{"block": true}"#.to_owned(),
        }
    }
}

impl Future for FakeReplyFuture {
    type Output = Result<HttpReply, TransportFailure>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().get_mut();
        match this.mode {
            ReplyMode::Panic => panic!("fake transport panicked"),
            ReplyMode::Delayed if !this.polled => {
                this.polled = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            ReplyMode::Json | ReplyMode::Delayed => Poll::Ready(Ok(Self::reply())),
        }
    }
}

struct FakeTransport {
    mode: ReplyMode,
    validating: bool,
}

impl OutboundHttp for FakeTransport {
    fn user_url_validation(&self) -> bool {
        self.validating
    }

    fn validate_url(
        &self,
        url: &str,
    ) -> impl Future<Output = Result<ValidatedDestination, TransportFailure>> + Send {
        let resolved = if self.validating {
            url.replacen("example.com", "93.184.216.34", 1)
        } else {
            url.to_owned()
        };
        ready(Ok(ValidatedDestination {
            url: resolved,
            host_header: "example.com".to_owned(),
        }))
    }

    fn safe_get(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<HttpReply, TransportFailure>> + Send {
        FakeReplyFuture::from(self.mode)
    }

    fn send(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<HttpReply, TransportFailure>> + Send {
        FakeReplyFuture::from(self.mode)
    }
}

impl From<ReplyMode> for FakeReplyFuture {
    fn from(mode: ReplyMode) -> Self {
        Self {
            mode,
            polled: false,
        }
    }
}

struct TestInterpreter {
    module_dirs: Vec<PathBuf>,
}

impl TestInterpreter {
    fn oracle() -> Self {
        Self {
            module_dirs: vec![site_packages()],
        }
    }

    const fn bare() -> Self {
        Self {
            module_dirs: Vec::new(),
        }
    }
}

impl InterpreterSource for TestInterpreter {
    fn interpreter(&self) -> Result<PythonHost, InterpreterUnavailable> {
        let config = HostConfig {
            module_dirs: self.module_dirs.clone(),
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
        };
        PythonHost::start(&config).map_err(|error| InterpreterUnavailable {
            message: error.to_string(),
        })
    }
}

fn lock_python() -> MutexGuard<'static, ()> {
    PYTHON_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn site_packages() -> PathBuf {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/oracle/litellm");
    let lib = project.join(".venv/lib");
    // Nextest runs separate processes and the merge queue starts without the task's uv sync.
    let lock = fs::File::open(project.join("uv.lock")).expect("oracle lockfile");
    lock.lock().expect("serialize oracle environment setup");
    if let Some(folder) = restricted_python_dir(&lib) {
        return folder;
    }
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut owned = Command::new("setpriv");
        owned.args(["--pdeathsig", "KILL", "--", "uv"]);
        owned
    };
    #[cfg(not(target_os = "linux"))]
    let mut command = Command::new("uv");
    let status = command
        .args(["sync", "--locked", "--inexact"])
        .current_dir(project)
        .status()
        .expect("start uv sync for the oracle environment");
    assert!(status.success(), "oracle uv sync failed: {status}");
    restricted_python_dir(&lib).expect("RestrictedPython in the synced oracle environment")
}

fn restricted_python_dir(lib: &Path) -> Option<PathBuf> {
    let listing = match fs::read_dir(lib) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        Err(error) => panic!("cannot read oracle venv library directory: {error}"),
    };
    listing
        .map(|entry| entry.expect("venv lib entry").path().join("site-packages"))
        .find(|folder| folder.join("RestrictedPython/__init__.py").is_file())
}

fn host_with<S>(source: S, mode: ReplyMode) -> PythonModuleHost<FakeTransport>
where
    S: InterpreterSource + 'static,
{
    let primitives = Primitives::new(FakeTransport {
        mode,
        validating: false,
    })
    .expect("primitive registry");
    PythonModuleHost::new(source, Arc::new(primitives))
}

fn test_host(mode: ReplyMode) -> PythonModuleHost<FakeTransport> {
    host_with(TestInterpreter::oracle(), mode)
}

fn program(source: &str) -> CompiledProgram {
    compile_sandboxed(source, DEFAULT_FILENAME).expect("pre-check accepts guardrail")
}

fn load(
    host: &PythonModuleHost<FakeTransport>,
    source: &str,
) -> Result<PythonModule, SandboxError<LoadFailure>> {
    host.load_module(&program(source), &build_sandbox_globals())
}

fn load_failure(
    host: &PythonModuleHost<FakeTransport>,
    program: &CompiledProgram,
) -> SandboxError<LoadFailure> {
    let Err(error) = host.load_module(program, &build_sandbox_globals()) else {
        panic!("expected the load to fail");
    };
    error
}

fn load_message(result: Result<PythonModule, SandboxError<LoadFailure>>) -> String {
    let Err(SandboxError::Failed(LoadFailure::Runtime(failure))) = result else {
        panic!("expected a load runtime failure");
    };
    failure.message
}

fn inputs() -> GuardrailValue {
    GuardrailValue::Object(BTreeMap::from([(
        "texts".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Text("hello".to_owned())]),
    )]))
}

fn request_data() -> GuardrailValue {
    GuardrailValue::Object(BTreeMap::from([(
        "model".to_owned(),
        GuardrailValue::Text("test-model".to_owned()),
    )]))
}

fn call_module(
    module: &PythonModule,
    input_type: &str,
) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
    module.call_text(inputs(), request_data(), input_type)
}

fn call_failure(module: &PythonModule) -> SandboxError<RuntimeFailure> {
    let Err(error) = call_module(module, "request") else {
        panic!("expected the guardrail call to fail");
    };
    error
}

fn runtime_message(result: Result<CallOutput, SandboxError<RuntimeFailure>>) -> String {
    let Err(SandboxError::Failed(failure)) = result else {
        panic!("expected a runtime failure");
    };
    failure.message
}

fn pending_runtime_message(output: CallOutput) -> String {
    let Err(SandboxError::Failed(failure)) = pending_value(output) else {
        panic!("expected a pending runtime failure");
    };
    failure.message
}

fn returned_value(output: CallOutput) -> GuardrailValue {
    let CallOutput::Value(value) = output else {
        panic!("expected a synchronous guardrail result");
    };
    value
}

fn drive(pending: &mut PendingCall) -> Result<GuardrailValue, SandboxError<RuntimeFailure>> {
    let mut context = Context::from_waker(Waker::noop());
    for _ in 0..8_u8 {
        let Poll::Ready(result) = pending.as_mut().poll(&mut context) else {
            continue;
        };
        return result;
    }
    Err(SandboxError::Failed(RuntimeFailure {
        message: "the custom code future did not finish".to_owned(),
    }))
}

fn pending_value(output: CallOutput) -> Result<GuardrailValue, SandboxError<RuntimeFailure>> {
    match output {
        CallOutput::Value(value) => Ok(value),
        CallOutput::Pending(mut pending) => drive(&mut pending),
    }
}

fn expected_action(action: &str, extra: Option<(&str, GuardrailValue)>) -> GuardrailValue {
    let mut entries =
        BTreeMap::from([("action".to_owned(), GuardrailValue::Text(action.to_owned()))]);
    if let Some((key, value)) = extra {
        entries.insert(key.to_owned(), value);
    }
    GuardrailValue::Object(entries)
}

fn text_array(values: &[&str]) -> GuardrailValue {
    GuardrailValue::Array(
        values
            .iter()
            .map(|text| GuardrailValue::Text((*text).to_owned()))
            .collect(),
    )
}

fn detach_site_packages(site_text: &str) {
    Python::attach(|py| {
        let sys = py.import("sys").expect("sys module");
        let path = sys.getattr("path").expect("sys.path");
        loop {
            let count = path
                .call_method1("count", (site_text,))
                .expect("path count")
                .extract::<usize>()
                .expect("path count number");
            if count == 0 {
                break;
            }
            drop(
                path.call_method1("remove", (site_text,))
                    .expect("remove site path"),
            );
        }
        let sys_modules = sys.getattr("modules").expect("sys.modules");
        let module_table = sys_modules.cast::<PyDict>().expect("sys.modules dict");
        let names: Vec<String> = module_table
            .iter()
            .filter_map(|(key, _value)| key.extract::<String>().ok())
            .filter(|name| name == "RestrictedPython" || name.starts_with("RestrictedPython."))
            .collect();
        for name in names {
            module_table
                .del_item(name)
                .expect("remove RestrictedPython module");
        }
    });
}

fn restore_site_packages(site_text: &str) {
    Python::attach(|py| {
        let sys = py.import("sys").expect("sys module");
        drop(
            sys.getattr("path")
                .expect("sys.path")
                .call_method1("insert", (0_i64, site_text))
                .expect("restore site path"),
        );
    });
}

#[test]
fn host_sync_guardrail_returns_allow_block_and_modify() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let allow_module = load(
        &host,
        "def apply_guardrail(inputs, request_data, input_type):\n    return allow()\n",
    )
    .expect("load allow");
    assert_eq!(
        returned_value(call_module(&allow_module, "request").expect("call allow")),
        expected_action("allow", None)
    );
    let block_module = load(
        &host,
        "def apply_guardrail(inputs, request_data, input_type):\n    return block(\"bad input\")\n",
    )
    .expect("load block");
    let block_expected = expected_action(
        "block",
        Some(("reason", GuardrailValue::Text("bad input".to_owned()))),
    );
    assert_eq!(
        returned_value(call_module(&block_module, "request").expect("call block")),
        block_expected
    );
    let modify_module = load(
        &host,
        "def apply_guardrail(inputs, request_data, input_type):\n    return modify(texts=[\"hidden\"])\n",
    )
    .expect("load modify");
    let modify_expected = expected_action("modify", Some(("texts", text_array(&["hidden"]))));
    assert_eq!(
        returned_value(call_module(&modify_module, "request").expect("call modify")),
        modify_expected
    );
}

#[test]
fn host_async_guardrail_awaits_http_get() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Delayed);
    let source = r#"async def apply_guardrail(inputs, request_data, input_type):
    response = await http_get("https://example.com/check")
    if response["success"] and response["body"]["block"]:
        return block("blocked by remote")
    return allow()
"#;
    let module = load(&host, source).expect("load async http");
    let output = call_module(&module, "request").expect("start async http");
    assert!(matches!(&output, CallOutput::Pending(_)));
    let value = pending_value(output).expect("run async http");
    assert_eq!(
        value,
        expected_action(
            "block",
            Some((
                "reason",
                GuardrailValue::Text("blocked by remote".to_owned())
            ))
        )
    );
}

#[test]
fn host_async_guardrail_returns_plain_value() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = r#"async def apply_guardrail(inputs, request_data, input_type):
    return modify(texts=[request_data["model"]])
"#;
    let module = load(&host, source).expect("load async plain");
    let output = call_module(&module, "request").expect("start async plain");
    assert!(matches!(&output, CallOutput::Pending(_)));
    let value = pending_value(output).expect("run async plain");
    assert_eq!(
        value,
        expected_action("modify", Some(("texts", text_array(&["test-model"]))))
    );
}

#[test]
fn host_while_true_stops_at_deadline() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = "def apply_guardrail(inputs, request_data, input_type):\n    while True:\n        pass\n    return allow()\n";
    let module = load(&host, source).expect("load while loop");
    let _deadline = deadline::enter(
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("deadline before now"),
        Arc::new(InterruptGate::new()),
    );
    let result = call_module(&module, "request");
    assert!(matches!(result, Err(SandboxError::Interrupted(_))));
}

#[test]
fn host_for_loop_stops_at_deadline_through_getiter() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = r#"def apply_guardrail(inputs, request_data, input_type):
    for text in inputs["texts"]:
        pass
    return allow()
"#;
    let module = load(&host, source).expect("load for loop");
    let _deadline = deadline::enter(
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("deadline before now"),
        Arc::new(InterruptGate::new()),
    );
    let result = call_module(&module, "request");
    assert!(matches!(result, Err(SandboxError::Interrupted(_))));
}

#[test]
fn host_dunder_attribute_rejected() {
    let _lock = lock_python();
    let source =
        "def apply_guardrail(inputs, request_data, input_type):\n    return ().__class__\n";
    let rejected = compile_sandboxed(source, DEFAULT_FILENAME);
    let Err(error) = rejected else {
        panic!("the pre-check must refuse dunder attributes");
    };
    assert!(error.to_string().contains("__class__"));
    let host = test_host(ReplyMode::Json);
    let mut compiled =
        program("def apply_guardrail(inputs, request_data, input_type):\n    return allow()\n");
    compiled.original = source.to_owned();
    let message = load_message(host.load_module(&compiled, &build_sandbox_globals()));
    assert!(message.contains("__class__"));
    assert!(message.contains("invalid attribute name"));
}

#[test]
fn host_format_and_write_guards() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let format_source = r#"def apply_guardrail(inputs, request_data, input_type):
    return "{0.__class__}".format(1)
"#;
    let format = load(&host, format_source).expect("load format traversal");
    assert_eq!(
        runtime_message(call_module(&format, "request")),
        "Using the format*() methods of `str` is not safe"
    );
    let item_source = "def apply_guardrail(inputs, request_data, input_type):\n    value = (1, 2)\n    value[0] = 3\n    return allow()\n";
    let item = load(&host, item_source).expect("load item write");
    assert_eq!(
        runtime_message(call_module(&item, "request")),
        "object does not support item or slice assignment"
    );
    let attribute_source = "def apply_guardrail(inputs, request_data, input_type):\n    value = ()\n    value.attribute = 1\n    return allow()\n";
    let attribute = load(&host, attribute_source).expect("load attribute write");
    assert_eq!(
        runtime_message(call_module(&attribute, "request")),
        "attribute-less object (assign or del)"
    );
}

#[test]
fn host_subscript_guard_reads_values() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = r#"def apply_guardrail(inputs, request_data, input_type):
    return modify(texts=[inputs["texts"][0]])
"#;
    let module = load(&host, source).expect("load subscript");
    let value = returned_value(call_module(&module, "request").expect("call subscript"));
    assert_eq!(
        value,
        expected_action("modify", Some(("texts", text_array(&["hello"]))))
    );
}

#[test]
fn host_iter_unpack_and_inplacevar_guards() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = "def apply_guardrail(inputs, request_data, input_type):\n    for first, second in [(2, 3)]:\n        total = first\n        total += second\n        return modify(texts=[str(total)])\n";
    let module = load(&host, source).expect("load unpack and inplacevar");
    let value = returned_value(call_module(&module, "request").expect("call unpack"));
    assert_eq!(
        value,
        expected_action("modify", Some(("texts", text_array(&["5"]))))
    );
}

#[test]
fn host_import_refused_by_precheck() {
    let rejected = compile_sandboxed(
        "import os\ndef apply_guardrail(inputs, request_data, input_type):\n    return allow()\n",
        DEFAULT_FILENAME,
    );
    let Err(error) = rejected else {
        panic!("the pre-check must refuse imports");
    };
    assert!(
        error
            .to_string()
            .contains("import statements are not allowed")
    );
}

#[test]
fn host_missing_and_non_callable_apply_guardrail() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let missing = load_failure(
        &host,
        &program("def other(inputs, request_data, input_type):\n    return allow()\n"),
    );
    assert!(matches!(
        missing,
        SandboxError::Failed(LoadFailure::MissingFunction)
    ));
    let literal = load_failure(&host, &program("apply_guardrail = 1\n"));
    assert!(matches!(
        literal,
        SandboxError::Failed(LoadFailure::NotCallable)
    ));
}

#[test]
fn host_system_exit_and_exception_mapping() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let exit_source =
        "def apply_guardrail(inputs, request_data, input_type):\n    raise SystemExit(\"bye\")\n";
    let exit_module = load(&host, exit_source).expect("load exit");
    let SandboxError::Exit(exit) = call_failure(&exit_module) else {
        panic!("expected a SystemExit exit");
    };
    assert_eq!(exit.kind, ExitKind::SystemExit);
    assert_eq!(exit.message, "bye");
    let error_source = "def apply_guardrail(inputs, request_data, input_type):\n    raise ValueError(\"bad input\")\n";
    let error_module = load(&host, error_source).expect("load ValueError");
    assert_eq!(
        runtime_message(call_module(&error_module, "request")),
        "bad input"
    );
}

#[test]
fn host_missing_restricted_python_names_install_hint() {
    let _lock = lock_python();
    let site_text = site_packages()
        .to_str()
        .expect("site-packages path is UTF-8")
        .to_owned();
    let host = host_with(TestInterpreter::bare(), ReplyMode::Json);
    detach_site_packages(&site_text);
    let result = host.load_module(
        &program("def apply_guardrail(inputs, request_data, input_type):\n    return allow()\n"),
        &build_sandbox_globals(),
    );
    restore_site_packages(&site_text);
    let message = load_message(result);
    assert!(message.contains("RestrictedPython is not installed"));
    assert!(message.contains("pip install 'RestrictedPython>=8.5,<9.0'"));
}

#[test]
fn host_rust_panic_maps_to_exit() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Panic);
    let source = r#"async def apply_guardrail(inputs, request_data, input_type):
    response = await http_get("https://example.com/panic")
    return allow()
"#;
    let module = load(&host, source).expect("load panic");
    let output = call_module(&module, "request").expect("start panic");
    let Err(failure) = pending_value(output) else {
        panic!("expected the panicking primitive to fail");
    };
    let SandboxError::Exit(exit) = failure else {
        panic!("expected a panic exit");
    };
    assert_eq!(exit.kind, ExitKind::Panic);
    assert!(exit.message.contains("fake transport panicked"));
}

#[test]
fn host_module_host_call_passes_input_type_name() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = "def apply_guardrail(inputs, request_data, input_type):\n    if input_type == \"response\":\n        return block(\"response blocked\")\n    return allow()\n";
    let module =
        ModuleHost::load(&host, &program(source), &build_sandbox_globals()).expect("trait load");
    let arguments = CallArguments {
        inputs: inputs(),
        request_data: request_data(),
        input_type: GuardrailInputType::Response,
    };
    let output = module.call(arguments).expect("trait call");
    assert_eq!(
        returned_value(output),
        expected_action(
            "block",
            Some((
                "reason",
                GuardrailValue::Text("response blocked".to_owned())
            ))
        )
    );
}

#[test]
fn host_async_guardrail_returns_allow() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source =
        "async def apply_guardrail(inputs, request_data, input_type):\n    return allow()\n";
    let module = load(&host, source).expect("load async allow");
    let output = call_module(&module, "request").expect("start async allow");
    assert!(matches!(&output, CallOutput::Pending(_)));
    let value = pending_value(output).expect("run async allow");
    assert_eq!(value, expected_action("allow", None));
}

#[test]
fn host_policy_allows_async_for_and_async_with() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = r#"async def apply_guardrail(inputs, request_data, input_type):
    async for item in inputs["texts"]:
        pass
    async with inputs["texts"]:
        pass
    return allow()
"#;
    drop(load(&host, source).expect("load async for and async with"));
}

#[test]
fn host_uses_top_level_builtins_and_dunder_builtins_dict() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = r#"def apply_guardrail(inputs, request_data, input_type):
    items = list((1, 2))
    mapping = dict(first="x")
    pair = tuple(items)
    return modify(texts=[str(len(items)), mapping["first"], str(pair)])
"#;
    let module = load(&host, source).expect("load builtins");
    module.runtime.host.attach(|py| {
        let function = module.apply_guardrail.bind(py);
        let namespace = function.getattr("__globals__").unwrap();
        let builtins = namespace.get_item("__builtins__").unwrap();
        assert!(namespace.get_item("dict").unwrap().is_callable());
        assert!(builtins.get_item("list").unwrap().is_callable());
        assert!(builtins.get_item("len").unwrap().is_callable());
        assert!(!builtins.contains("__import__").unwrap());
    });
    let value = returned_value(call_module(&module, "request").expect("call builtins"));
    assert_eq!(
        value,
        expected_action("modify", Some(("texts", text_array(&["2", "x", "(1, 2)"]))))
    );
}

#[test]
fn host_all_augmented_assignment_operators() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = "def apply_guardrail(inputs, request_data, input_type):\n    a = 5\n    a += 2\n    a -= 1\n    a *= 3\n    a /= 2\n    a //= 2\n    a %= 4\n    b = 2\n    b **= 3\n    c = 12\n    c &= 10\n    c |= 1\n    c ^= 3\n    d = 1\n    d <<= 3\n    e = 16\n    e >>= 2\n    return modify(texts=[str(a), str(b), str(c), str(d), str(e)])\n";
    let module = load(&host, source).expect("load operators");
    let value = returned_value(call_module(&module, "request").expect("call operators"));
    assert_eq!(
        value,
        expected_action(
            "modify",
            Some(("texts", text_array(&["0.0", "8", "10", "8", "4"])))
        )
    );
}

#[test]
fn host_matrix_multiply_operator_error() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = "def apply_guardrail(inputs, request_data, input_type):\n    a = 1\n    a @= 2\n    return allow()\n";
    let module = load(&host, source).expect("load matmul");
    assert_eq!(
        runtime_message(call_module(&module, "request")),
        "unsupported operand type(s) for @=: 'int' and 'int'"
    );
}

#[test]
fn host_attribute_read_through_safer_getattr() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = r#"def apply_guardrail(inputs, request_data, input_type):
    return modify(texts=["abc".upper()])
"#;
    let module = load(&host, source).expect("load attribute read");
    let value = returned_value(call_module(&module, "request").expect("call attribute read"));
    assert_eq!(
        value,
        expected_action("modify", Some(("texts", text_array(&["ABC"]))))
    );
}

#[test]
fn host_primitive_argument_errors_become_type_errors() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let allow_source =
        "def apply_guardrail(inputs, request_data, input_type):\n    return allow(1)\n";
    let allow_module = load(&host, allow_source).expect("load allow extra argument");
    assert_eq!(
        runtime_message(call_module(&allow_module, "request")),
        "primitive allow takes 0 arguments but got 1"
    );
    let duplicate_source = "def apply_guardrail(inputs, request_data, input_type):\n    return block(\"a\", reason=\"b\")\n";
    let duplicate_module = load(&host, duplicate_source).expect("load block duplicate argument");
    assert_eq!(
        runtime_message(call_module(&duplicate_module, "request")),
        "primitive block got the argument reason twice"
    );
    let shape_source =
        "def apply_guardrail(inputs, request_data, input_type):\n    return block(1)\n";
    let shape_module = load(&host, shape_source).expect("load block wrong shape");
    assert_eq!(
        runtime_message(call_module(&shape_module, "request")),
        "primitive block got arguments of the wrong shape"
    );
}

#[test]
fn host_http_awaitable_send_before_await_fails() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = r#"def apply_guardrail(inputs, request_data, input_type):
    pending = http_get("https://example.com/check")
    pending.send("early")
    return allow()
"#;
    let module = load(&host, source).expect("load early send");
    assert_eq!(
        runtime_message(call_module(&module, "request")),
        "the HTTP primitive result was sent before it was awaited"
    );
}

#[test]
fn host_http_primitive_awaited_twice_fails() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let source = r#"async def apply_guardrail(inputs, request_data, input_type):
    pending = http_get("https://example.com/check")
    first = await pending
    second = await pending
    return allow()
"#;
    let module = load(&host, source).expect("load double await");
    let output = call_module(&module, "request").expect("start double await");
    let Err(SandboxError::Failed(failure)) = pending_value(output) else {
        panic!("expected the second await to fail");
    };
    assert_eq!(
        failure.message,
        "custom code awaited an HTTP primitive more than once"
    );
}

#[test]
fn host_keyboard_interrupt_and_base_exception_map_to_exit() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let keyboard_source = "def apply_guardrail(inputs, request_data, input_type):\n    raise KeyboardInterrupt(\"stop\")\n";
    let keyboard_module = load(&host, keyboard_source).expect("load KeyboardInterrupt");
    let SandboxError::Exit(keyboard) = call_failure(&keyboard_module) else {
        panic!("expected a KeyboardInterrupt exit");
    };
    assert_eq!(keyboard.kind, ExitKind::KeyboardInterrupt);
    assert_eq!(keyboard.message, "stop");
    let base_source = "def apply_guardrail(inputs, request_data, input_type):\n    raise BaseException(\"base\")\n";
    let base_module = load(&host, base_source).expect("load BaseException");
    let SandboxError::Exit(base_exit) = call_failure(&base_module) else {
        panic!("expected a BaseException exit");
    };
    assert_eq!(base_exit.kind, ExitKind::BaseException);
    assert_eq!(base_exit.message, "base");
}

#[test]
fn host_sync_guardrail_returning_http_get_is_awaited() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Delayed);
    let source = r#"def apply_guardrail(inputs, request_data, input_type):
    return http_get("https://example.com/check")
"#;
    let module = load(&host, source).expect("load sync http return");
    let output = call_module(&module, "request").expect("start sync http return");
    assert!(matches!(&output, CallOutput::Pending(_)));
    let value = pending_value(output).expect("run sync http return");
    let body = GuardrailValue::Object(BTreeMap::from([(
        "block".to_owned(),
        GuardrailValue::Boolean(true),
    )]));
    let expected = GuardrailValue::Object(BTreeMap::from([
        ("body".to_owned(), body),
        ("error".to_owned(), GuardrailValue::Null),
        (
            "headers".to_owned(),
            GuardrailValue::Object(BTreeMap::new()),
        ),
        ("status_code".to_owned(), GuardrailValue::SignedInteger(200)),
        ("success".to_owned(), GuardrailValue::Boolean(true)),
    ]));
    assert_eq!(value, expected);
}

#[test]
fn host_http_primitive_errors_report_runtime_failure() {
    let _lock = lock_python();
    let host = test_host(ReplyMode::Json);
    let sync_source =
        "def apply_guardrail(inputs, request_data, input_type):\n    return http_get()\n";
    let sync_module = load(&host, sync_source).expect("load sync invalid http");
    let sync_output = call_module(&sync_module, "request").expect("start sync invalid http");
    assert_eq!(
        pending_runtime_message(sync_output),
        "primitive http_get got arguments of the wrong shape"
    );
    let async_source = "async def apply_guardrail(inputs, request_data, input_type):\n    await http_get()\n    return allow()\n";
    let async_module = load(&host, async_source).expect("load async invalid http");
    let async_output = call_module(&async_module, "request").expect("start async invalid http");
    assert_eq!(
        pending_runtime_message(async_output),
        "primitive http_get got arguments of the wrong shape"
    );
}
