use super::{Answer, GenericOutcome, RequestMap, failed, relay::Relay};
use crate::router_call::convert::ConvertError;
use pyo3::{prelude::*, types::PyDict};
use tokio::task::block_in_place;

// Wheel calls can block on this same runtime, including the synchronous iterator of a stream.
#[cfg_attr(test, mutants::skip)]
pub(super) fn invoke(name: &str, mut args: RequestMap) -> Answer {
    args.shift_remove("client");
    let text = serde_json::to_string(&args).map_err(failed)?;
    block_in_place(|| Python::attach(|py| call(py, name, &text))).map_err(failed)
}

#[cfg_attr(test, mutants::skip)]
fn call(py: Python<'_>, name: &str, text: &str) -> PyResult<GenericOutcome> {
    let json = py.import("json")?;
    let kwargs = json.call_method1("loads", (text,))?.cast_into::<PyDict>()?;
    if kwargs.contains("_file_encoding")? {
        kwargs.del_item("_file_encoding")?;
        let base64 = py.import("base64")?;
        for key in ["file", "image", "mask"] {
            if let Some(value) = kwargs.get_item(key)? {
                kwargs.set_item(key, base64.call_method1("b64decode", (value,))?)?;
            }
        }
    }
    let vector = matches!(name, "search" | "asearch");
    let module = if vector {
        "betterlite.vector_stores"
    } else {
        "betterlite"
    };
    let pending = py.import(module)?.call_method(name, (), Some(&kwargs))?;
    let answer = if name.starts_with('a') {
        py.import("asyncio")?.call_method1("run", (pending,))?
    } else {
        pending
    };
    if answer.hasattr("chunk")? {
        let stream = Relay::Events(answer.unbind());
        return Ok(GenericOutcome::Stream(Box::new(stream)));
    }
    let body = if vector {
        json.call_method1("dumps", (answer,))?
    } else {
        answer.call_method0("model_dump_json")?
    };
    let text_out: String = body.extract()?;
    let result = serde_json::from_str(&text_out).map_err(|source| ConvertError::Json { source })?;
    Ok(GenericOutcome::Json(result))
}
