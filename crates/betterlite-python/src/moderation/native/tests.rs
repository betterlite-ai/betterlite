#![cfg(test)]

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use rstest::rstest;

use crate::moderation::error::NativeTextError;
use crate::moderation::native::text_wire;

#[derive(Debug, Clone, Copy)]
enum Envelope {
    Named,
    // serde reads TextCallWire from a list as well, its arguments first
    Positional,
}

// TextCallWire refuses the later timeout, so only a scan that runs first can answer with the limit
#[rstest]
#[case::over_the_limit(257, true)]
#[case::at_the_limit(256, false)]
fn text_wire_counts_collections_before_decoding(
    #[case] count: usize,
    #[case] refused: bool,
    #[values(Envelope::Named, Envelope::Positional)] envelope: Envelope,
) {
    let names = vec![r#""x""#; count].join(",");
    let arguments = format!(r#"{{"additional_drop_params":[{names}],"timeout":"soon"}}"#);
    let call = match envelope {
        Envelope::Named => format!(r#"{{"arguments":{arguments},"settings":{{}}}}"#),
        Envelope::Positional => format!("[{arguments},{{}}]"),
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
