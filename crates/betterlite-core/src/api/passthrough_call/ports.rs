use std::sync::Arc;

use betterlite_streaming::collected_assembly::counter::CollectedCounter;

use super::aws::AwsPassthrough;

// The ports a call comes in with: the AWS signer and the bundled cl100k counter, each built once by the caller.
#[derive(Clone)]
pub struct PassthroughPorts {
    pub aws: Arc<dyn AwsPassthrough>,
    pub counter: CollectedCounter,
}
