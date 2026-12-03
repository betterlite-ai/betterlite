use super::super::stream_cost::GatewayStreamCosts;
use super::load;
use super::state_for;
use chrono::Utc;

#[test]
fn a_priced_deployment_has_a_stream_response_cost() {
    let config = load(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_key: oracle-key\n",
    );
    let state = state_for(&config);
    let deployment = state.executor.deployments.first().unwrap();
    let costs = GatewayStreamCosts::new(&state, Utc::now());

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
    let costs = GatewayStreamCosts::new(&state, Utc::now());

    assert!(
        costs
            .for_call(Some(deployment.model_id.as_str()), "messages-test")
            .is_none()
    );
}

#[test]
fn an_unpriced_deployment_does_not_borrow_its_group_cost() {
    let config = load(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_key: oracle-key\n    model_info:\n      id: priced-deployment\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-oracle-unpriced-1\n      api_key: oracle-key\n    model_info:\n      id: unpriced-deployment\n",
    );
    let state = state_for(&config);
    let costs = GatewayStreamCosts::new(&state, Utc::now());

    assert!(
        costs
            .for_call(Some("priced-deployment"), "messages-test")
            .is_some()
    );
    assert!(
        costs
            .for_call(Some("unpriced-deployment"), "messages-test")
            .is_none()
    );
}
