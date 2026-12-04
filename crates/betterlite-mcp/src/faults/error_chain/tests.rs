#![cfg(test)]

use super::error_chain;
use derive_more::Display;
use std::error::Error as StdError;
use thiserror::Error;

#[derive(Debug, Error)]
#[error("layer {name}")]
struct Layer {
    name: &'static str,
    source: Option<Box<Self>>,
}

#[test]
fn outermost_first() {
    let error = Layer {
        name: "outer",
        source: Some(Box::new(Layer {
            name: "middle",
            source: Some(Box::new(Layer {
                name: "inner",
                source: None,
            })),
        })),
    };
    assert_eq!(
        error_chain(&error)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["layer outer", "layer middle", "layer inner"]
    );
    let single = Layer {
        name: "single",
        source: None,
    };
    assert_eq!(error_chain(&single).len(), 1);
}

#[derive(Debug, Display)]
#[display("cycle")]
struct Cycle;

impl StdError for Cycle {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self)
    }
}

#[test]
fn cyclic_source_terminates() {
    assert_eq!(error_chain(&Cycle).len(), 1);
}
