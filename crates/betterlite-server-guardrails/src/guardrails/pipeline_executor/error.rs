use thiserror::Error;

// The executor's own failures; every guardrail failure is a step outcome instead
#[derive(Debug, Error)]
pub enum PipelineExecError {
    #[error("metadata must be an object")]
    MetadataNotObject,
}
