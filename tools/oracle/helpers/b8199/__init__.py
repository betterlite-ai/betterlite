import asyncio
from typing import Final

from litellm.proxy._experimental.mcp_server.contracts import OperationContext
from litellm.proxy._experimental.mcp_server.mcp_server_manager import global_mcp_server_manager
from litellm.proxy._experimental.mcp_server.operations import (
    GatewayOperations,
    prepare_context,
)
from litellm.proxy._experimental.mcp_server.tool_outcome import WireCompat
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import (
    CallToolRequest,
    CallToolRequestParams,
    DiscoverRequest,
    GetPromptRequest,
    GetPromptRequestParams,
    ListPromptsRequest,
    ListResourcesRequest,
    ListResourceTemplatesRequest,
    ListToolsRequest,
    ReadResourceRequest,
    ReadResourceRequestParams,
)
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException

from .contracts import ContextInput, Fixture, Input
from .projections import (
    call_answer,
    discovery_answer,
    json_list,
    json_map,
    prompt_answer,
    prompts_answer,
    rejection_answer,
    resource_answer,
    resources_answer,
    templates_answer,
    tools_answer,
)
from .scenario import ReplayManager

SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)


def build_context(context: ContextInput) -> OperationContext:
    trace = context["trace_id"]
    return prepare_context(
        mcp_servers=context["mcp_servers"],
        raw_headers=None if trace is None else {"x-litellm-trace-id": trace},
        client_ip=context["client_ip"],
        mcp_proxy_mode=context["mcp_proxy_mode"],
        wire_compat=WireCompat.LEGACY if context["wire_compat"] == "legacy" else WireCompat.MODERN,
        protocol_version=context["protocol_version"],
    )


async def answer(value: Input) -> JsonValue:
    context = build_context(value["context"])
    gateway = GatewayOperations()
    operation = value["operation"]
    result: JsonValue
    if operation == "prepare_context":
        raw = context.raw_headers
        servers = context.mcp_servers
        result = {
            "operation": "prepare_context",
            "context": {
                "mcp_servers": None if servers is None else json_list(servers),
                "client_ip": context.client_ip,
                "mcp_proxy_mode": context.mcp_proxy_mode,
                "wire_compat": context.wire_compat.value,
                "protocol_version": context.protocol_version,
                "raw_headers": None if raw is None else json_map(raw),
            },
        }
    elif operation == "discover":
        discovery = await gateway.execute(DiscoverRequest(params=None), context)
        result = discovery_answer(discovery.model_dump_json(exclude_none=True))
    elif operation == "list_tools":
        tools = await gateway.execute(ListToolsRequest(), context)
        result = tools_answer(tools.model_dump_json(exclude_none=True))
    elif operation == "call_tool":
        call = value["call"]
        call_request = CallToolRequest(
            params=CallToolRequestParams(name=call["name"], arguments=call["arguments"])
        )
        outcome = await gateway.execute(call_request, context)
        result = call_answer(outcome.model_dump_json(exclude_none=True))
    elif operation == "list_prompts":
        prompts = await gateway.execute(ListPromptsRequest(), context)
        result = prompts_answer(prompts.model_dump_json(exclude_none=True))
    elif operation == "get_prompt":
        prompt_request = GetPromptRequest(
            params=GetPromptRequestParams(
                name=value["prompt"], arguments=value["call"]["arguments"]
            )
        )
        prompt = await gateway.execute(prompt_request, context)
        result = prompt_answer(prompt.model_dump_json(exclude_none=True))
    elif operation == "list_resources":
        resources = await gateway.execute(ListResourcesRequest(), context)
        result = resources_answer(resources.model_dump_json(exclude_none=True))
    elif operation == "list_resource_templates":
        templates = await gateway.execute(ListResourceTemplatesRequest(), context)
        result = templates_answer(templates.model_dump_json(exclude_none=True))
    else:
        resource_request = ReadResourceRequest(
            params=ReadResourceRequestParams(uri=value["resource"])
        )
        resource = await gateway.execute(resource_request, context)
        result = resource_answer(resource.model_dump_json(exclude_none=True))
    return result


def run(value: Input) -> JsonValue:
    manager = global_mcp_server_manager
    previous_class = manager.__class__
    previous_config = manager.config_mcp_servers
    previous_registry = manager.registry
    previous_mapping = manager.tool_name_to_mcp_server_name_mapping
    fixtures: dict[str, Fixture] = {item["server"]["server_id"]: item for item in value["servers"]}
    ReplayManager.fixtures = fixtures
    ReplayManager.outcome = value["call"]["outcome"]
    configured = [SERVER.validate_python(item["server"]) for item in value["servers"]]
    manager.__class__ = ReplayManager
    manager.config_mcp_servers = {server.server_id: server for server in configured}
    manager.registry = {}
    manager.tool_name_to_mcp_server_name_mapping = dict(value["owners"])
    try:
        try:
            return asyncio.run(answer(value))
        except HTTPException as error:
            return rejection_answer(value["operation"], error)
    finally:
        manager.__class__ = previous_class
        manager.config_mcp_servers = previous_config
        manager.registry = previous_registry
        manager.tool_name_to_mcp_server_name_mapping = previous_mapping
        ReplayManager.fixtures = {}
