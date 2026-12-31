#![cfg(test)]

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use rstest::rstest;

use crate::moderation::error::NativeTextError;
use crate::moderation::native::text_wire;

// TextCallWire refuses the later timeout, so only a scan that runs first can answer with the limit
#[rstest]
#[case::over_the_limit(257, true)]
#[case::at_the_limit(256, false)]
fn text_wire_counts_collections_before_decoding(
    #[case] count: usize,
    #[case] refused: bool,
    #[values(false, true)] positional: bool,
) {
    let names = vec![r#""x""#; count].join(",");
    let arguments = format!(r#"{{"additional_drop_params":[{names}],"timeout":"soon"}}"#);
    // serde reads TextCallWire from a list as well, its arguments first
    let call = if positional {
        format!("[{arguments},{{}}]")
    } else {
        format!(r#"{{"arguments":{arguments},"settings":{{}}}}"#)
    };
    let Err(error) = text_wire(&call) else {
        panic!("a text call with a string timeout decoded");
    };
    Python::initialize();
    Python::attach(|py| {
        assert_eq!(error.is_instance_of::<NativeTextError>(py), refused);
        assert_eq!(error.is_instance_of::<PyValueError>(py), !refused);
        let message = error.value(py).to_string();
        assert_eq!(
            message.contains("additional_drop_params exceeds"),
            refused,
            "{message}"
        );
    });
}
