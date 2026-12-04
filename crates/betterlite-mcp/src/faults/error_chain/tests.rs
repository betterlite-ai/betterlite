#![cfg(test)]

use super::error_chain;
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

#[derive(Debug)]
struct Cycle;

impl std::fmt::Display for Cycle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("cycle")
    }
}

impl std::error::Error for Cycle {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self)
    }
}

#[test]
fn cyclic_source_terminates() {
    assert_eq!(error_chain(&Cycle).len(), 1);
}
