use super::BedrockChat;
use super::gateway::provider_error;
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use betterlite_bedrock::aws_endpoints::live_reads::{AwsRead, read_environment};

// converse_handler's order: the region the deployment does not name, the bearer when the call has no api_key, then the endpoint on every call
pub(super) async fn stage(
    provider: BedrockChat,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    if provider != BedrockChat::Runtime {
        return Ok(());
    }
    // the reads are chosen and the secrets cloned before the await, since bedrock() borrows the whole deployment
    let (secrets, reads) = {
        // a deployment without its Bedrock runtime reads nothing, so prepare answers the unavailable error as before
        let Ok((shared, runtime, index)) = deployment.bedrock() else {
            return Ok(());
        };
        let Some(aws) = runtime.settings.deployments.get(index) else {
            return Ok(());
        };
        let mut reads = Vec::new();
        if aws.region_name.is_none() {
            reads.push(AwsRead::RegionNames);
        }
        if deployment.api_key.is_none() {
            reads.push(AwsRead::BearerToken);
        }
        reads.push(AwsRead::RuntimeEndpoint);
        (shared.secrets.clone(), reads)
    };
    let environment = read_environment(&secrets, &reads)
        .await
        .map_err(|error| provider_error(500, error))?;
    deployment.aws_environment = Some(environment);
    Ok(())
}
