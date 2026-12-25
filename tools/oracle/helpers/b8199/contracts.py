from typing import Literal, TypedDict

from litellm.types.mcp import MCPTransportType
from pydantic import JsonValue


class Server(TypedDict):
    server_id: str
    name: str
    transport: MCPTransportType
    allow_all_keys: bool


class Fixture(TypedDict):
    server: Server
    names: list[str]
    fail: bool


class ContextInput(TypedDict):
    mcp_servers: list[str] | None
    client_ip: str | None
    mcp_proxy_mode: bool
    wire_compat: Literal["legacy", "modern"]
    protocol_version: str | None
    trace_id: str | None


class CallInput(TypedDict):
    name: str
    arguments: dict[str, str]
    outcome: Literal["text", "http_403", "upstream_auth", "missing_env"]


class Input(TypedDict):
    operation: Literal[
        "prepare_context",
        "discover",
        "list_tools",
        "call_tool",
        "list_prompts",
        "get_prompt",
        "list_resources",
        "list_resource_templates",
        "read_resource",
    ]
    context: ContextInput
    servers: list[Fixture]
    owners: dict[str, str]
    prompt: str
    resource: str
    call: CallInput


class ToolSpec(TypedDict):
    name: str
    inputSchema: dict[str, JsonValue]
