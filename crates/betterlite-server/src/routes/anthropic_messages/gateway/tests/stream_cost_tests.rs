use super::super::stream_cost::GatewayStreamCosts;
use super::load;
use super::state_for;

#[test]
fn a_priced_deployment_has_a_stream_response_cost() {
    let config = load(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_key: oracle-key\n",
    );
    let state = state_for(&config);
    let deployment = state.executor.deployments.first().unwrap();
    let costs = GatewayStreamCosts::new(&state);

    assert!(
        costs
            .for_call(Some(deployment.model_id.as_str()), "messages-test")
            .is_some()
    );
}

#[test]
fn an_unpriced_deployment_has_no_stream_response_cost() {
    let config = load(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-oracle-unpriced-1\n      api_key: oracle-key\n",
    );
    let state = state_for(&config);
    let deployment = state.executor.deployments.first().unwrap();
    let costs = GatewayStreamCosts::new(&state);

    assert!(
        costs
            .for_call(Some(deployment.model_id.as_str()), "messages-test")
            .is_none()
    );
}
