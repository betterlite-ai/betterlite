import sys
from types import ModuleType
from typing import Final, Literal, TypeAlias, TypedDict

import litellm
from litellm.proxy.pass_through_endpoints import (
    llm_passthrough_endpoints as endpoint_module,
)
from pydantic import JsonValue

PROXY_MODULE: Final = "litellm.proxy.proxy_server"


class ProxyServer(ModuleType):
    general_settings: dict[str, JsonValue]


class AgentRuntimeRouteInput(TypedDict):
    function: Literal["agent_runtime_route"]
    endpoints: list[str]


class AgentRuntimeDisabledInput(TypedDict):
    function: Literal["agent_runtime_disabled"]
    general_settings: dict[str, JsonValue]


Input: TypeAlias = AgentRuntimeRouteInput | AgentRuntimeDisabledInput


# The setting is read off the proxy_server globals at call time, so the fake module stands in for them.
def disabled_answer(call: AgentRuntimeDisabledInput) -> bool:
    proxy_server = ProxyServer(PROXY_MODULE)
    proxy_server.general_settings = call["general_settings"]
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = proxy_server
    try:
        return endpoint_module._is_bedrock_agent_runtime_passthrough_disabled()  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L1860
    finally:
        if saved is None:
            sys.modules.pop(PROXY_MODULE, None)
        else:
            sys.modules[PROXY_MODULE] = saved


def run(input_value: Input) -> dict[str, JsonValue]:
    litellm.suppress_debug_info = True
    if input_value["function"] == "agent_runtime_route":
        return {
            "result": [
                endpoint_module._is_bedrock_agent_runtime_route(endpoint)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L1854
                for endpoint in input_value["endpoints"]
            ],
        }
    return {"result": disabled_answer(input_value)}
