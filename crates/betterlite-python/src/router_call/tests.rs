#![cfg(test)]

use betterlite_sdk::completion_request::ports::PricingRegistration as _;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::completion::{self, ports::RegisteredPrices};
use crate::responses::tool_calls::NativeToolCalls;

use super::register;

#[test]
fn register_adds_the_router_classes() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "router_call_test").unwrap();
        register(&module).unwrap();
        assert!(module.hasattr("NativeRouter").unwrap());
        assert!(module.hasattr("NativeRouterChatStream").unwrap());
        assert!(module.hasattr("NativeRouterMessagesStream").unwrap());
    });
}

const REQUEST: &str = r#"{"model":"openai/gpt-4o","messages":[{"role":"user","content":"Hi"}],"mock_response":"ok","input_cost_per_token":0.1,"output_cost_per_token":0.2}"#;
const EAST: &str = r#"{"model_list":[{"model_name":"primary","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"east"}}]}"#;

fn pricing_calls<'py>(py: Python<'py>, settings: &str) -> Bound<'py, PyDict> {
    let module = PyModule::new(py, "pricing_test").unwrap();
    completion::register(&module).unwrap();
    register(&module).unwrap();
    let prices = module.getattr("REGISTERED_PRICES").unwrap();
    let tools = Bound::new(py, NativeToolCalls::new().unwrap()).unwrap();
    let router = module
        .getattr("NativeRouter")
        .unwrap()
        .call1((settings, tools, &prices))
        .unwrap();
    let direct = module
        .getattr("NativeSession")
        .unwrap()
        .call_method1("priced", ("{}", &prices))
        .unwrap();
    let calls = PyDict::new(py);
    calls.set_item("prices", prices).unwrap();
    calls.set_item("router", router).unwrap();
    calls.set_item("direct", direct).unwrap();
    calls
}

#[test]
fn routed_registration_uses_only_the_picked_id() {
    Python::initialize();
    Python::attach(|py| {
        let calls = pricing_calls(py, EAST);
        let prices = calls.get_item("prices").unwrap().unwrap();
        let registry = prices.cast::<RegisteredPrices>().unwrap();
        let retained = &registry.get().registry;
        let direct = calls.get_item("direct").unwrap().unwrap();
        let wire = format!(r#"{{"arguments":{REQUEST},"settings":{{}}}}"#);
        direct.call_method1("register_prices", (wire,)).unwrap();
        let shared = retained.registered_pricing("openai/gpt-4o");
        assert!(shared.contains_key("input_cost_per_token"));
        let router = calls.get_item("router").unwrap().unwrap();
        let register_call = router.getattr("registration").unwrap();
        let routed = REQUEST
            .replace("openai/gpt-4o", "primary")
            .replace("0.1", "0.5");
        register_call
            .call_method1("register_prices", (routed,))
            .unwrap();
        let east = retained.registered_pricing("east");
        assert!(east.contains_key("input_cost_per_token"));
        assert_ne!(
            east.get("input_cost_per_token"),
            shared.get("input_cost_per_token")
        );
        let missing = REQUEST.replace("openai/gpt-4o", "no-such-group");
        let failure = register_call
            .call_method1("register_prices", (missing,))
            .unwrap_err();
        assert!(failure.to_string().contains("BadRequestError"));
        assert_eq!(retained.registered_pricing("openai/gpt-4o"), shared);
    });
}

#[test]
fn rebuilding_router_reapplies_only_configured_rates() {
    Python::initialize();
    Python::attach(|py| {
        let calls = pricing_calls(py, EAST);
        let prices = calls.get_item("prices").unwrap().unwrap();
        let registry = prices.cast::<RegisteredPrices>().unwrap();
        let retained = &registry.get().registry;
        let router = calls.get_item("router").unwrap().unwrap();
        let request = REQUEST.replace("openai/gpt-4o", "primary");
        router
            .getattr("registration")
            .unwrap()
            .call_method1("register_prices", (request,))
            .unwrap();
        let east = retained.registered_pricing("east");
        assert!(east.contains_key("output_cost_per_token"));
        let settings = EAST.replace(
            r#""id":"east""#,
            r#""id":"east","input_cost_per_token":0.5"#,
        );
        let tools = Bound::new(py, NativeToolCalls::new().unwrap()).unwrap();
        router.get_type().call1((settings, tools, &prices)).unwrap();
        let rebuilt = retained.registered_pricing("east");
        assert_ne!(
            rebuilt.get("input_cost_per_token"),
            east.get("input_cost_per_token")
        );
        assert_eq!(
            rebuilt.get("output_cost_per_token"),
            east.get("output_cost_per_token")
        );
    });
}

#[test]
fn async_registration_and_shared_fallback() {
    Python::initialize();
    Python::attach(|py| {
        let calls = pricing_calls(py, EAST);
        py.run(c"import asyncio, json
messages = [dict(role='user', content='Hi')]
async def setup():
    request = dict(model='openai/gpt-4o', messages=messages, mock_response='ok',
                   input_cost_per_token=0.1, output_cost_per_token=0.2)
    await direct.aregister_prices(json.dumps(dict(arguments=request, settings={})))
    request.update(model='primary', output_cost_per_token=0.7)
    await router.registration.aregister_prices(json.dumps(request))
asyncio.run(asyncio.wait_for(setup(), timeout=30))
mock = dict(object='chat.completion.chunk', id='abc', choices=[dict(index=0, delta=dict(content='hi'))],
            usage=dict(prompt_tokens=8, completion_tokens=1, total_tokens=9))
request = dict(model='primary', messages=messages, stream=True, mock_response=[mock],
               stream_options=dict(include_usage=True))
stream = router.completion(json.dumps(request))
costs = [data['usage']['cost'] for text in iter(stream.next_chunk, None)
         if (data := json.loads(text)).get('usage')]
assert costs == [1.0], costs
", Some(&calls), None).unwrap();
        let prices = calls.get_item("prices").unwrap().unwrap();
        let registry = prices.cast::<RegisteredPrices>().unwrap();
        let east = registry.get().registry.registered_pricing("east");
        assert!(east.contains_key("output_cost_per_token"));
    });
}

#[test]
fn routed_tools_use_deployment_rates() {
    Python::initialize();
    Python::attach(|py| {
        let settings = r#"{"model_list":[{"model_name":"tools","litellm_params":{
            "model":"gemini/gemini-2.5-flash","google_maps_grounding_cost_per_query":0.3,
            "search_context_cost_per_query":{"search_context_size_medium":0.4}},
            "model_info":{"id":"tools-east","input_cost_per_token":0.1,"output_cost_per_token":0.2}}]}"#;
        let calls = pricing_calls(py, settings);
        py.run(c"import json
usage = dict(prompt_tokens=8, completion_tokens=1, total_tokens=9,
             server_tool_use=dict(web_search_requests=2),
             prompt_tokens_details=dict(google_maps_grounding_requests=2))
mock = dict(object='chat.completion.chunk', id='abc', choices=[dict(index=0, delta=dict(content='hi'))], usage=usage)
request = dict(model='tools', messages=[dict(role='user', content='Hi')], stream=True,
               mock_response=[mock], stream_options=dict(include_usage=True),
               google_maps_grounding_cost_per_query=0.9)
stream = router.completion(json.dumps(request))
last = list(iter(stream.next_chunk, None))[-1]
assert json.loads(last)['usage']['cost'] == 1.7, last
", Some(&calls), None).unwrap();
    });
}
