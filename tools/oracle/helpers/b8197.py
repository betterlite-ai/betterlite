import asyncio
import json
from collections.abc import Mapping
from typing import ClassVar, Final, Literal, NotRequired, TypedDict

from litellm.experimental_mcp_client.client import MCPClient
from litellm.proxy._experimental.mcp_server.mcp_server_manager import (
    MCPServerManager,
    global_mcp_server_manager,
)
from litellm.proxy._experimental.mcp_server.operations import GatewayOperations, prepare_context
from litellm.proxy._experimental.mcp_server.outbound_credentials.resolver import (
    UpstreamCredentialProvider,
)
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp import MCPUpstreamProtocol
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import (
    ListPromptsRequest,
    ListResourcesRequest,
    ListResourceTemplatesRequest,
    ListToolsRequest,
    Prompt,
    Resource,
    ResourceTemplate,
    Tool,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override


class Server(TypedDict):
    server_id: str
    name: str
    transport: Literal["http"]
    alias: NotRequired[str]
    allowed_tools: NotRequired[list[str]]
    disallowed_tools: NotRequired[list[str]]
    tool_name_to_display_name: NotRequired[dict[str, str]]


class Fixture(TypedDict):
    server: Server
    names: list[str]
    fail: bool


class Input(TypedDict):
    kind: Literal["tools", "prompts", "resources", "templates"]
    servers: list[Fixture]


class ToolSpec(TypedDict):
    name: str
    inputSchema: dict[str, JsonValue]


TOOL: Final[TypeAdapter[Tool]] = TypeAdapter(Tool)


class ReplayClient(MCPClient):
    names: list[str]
    fail: bool

    @override
    async def discovery_auth_fingerprint(self) -> str:
        return "oracle"

    @override
    async def list_tools(self, raise_on_error: bool = False) -> list[Tool]:
        if self.fail:
            raise ConnectionError("fixture failure")
        return [
            TOOL.validate_python(ToolSpec(name=name, inputSchema={})) for name in self.names
        ]

    @override
    async def list_prompts(self, *, raise_on_error: bool = False) -> list[Prompt]:
        if self.fail:
            raise ConnectionError("fixture failure")
        return [Prompt(name=name) for name in self.names]

    @override
    async def list_resources(self, *, raise_on_error: bool = False) -> list[Resource]:
        if self.fail:
            raise ConnectionError("fixture failure")
        return [Resource(name=name, uri="file:///item") for name in self.names]

    @override
    async def list_resource_templates(
        self, *, raise_on_error: bool = False
    ) -> list[ResourceTemplate]:
        if self.fail:
            raise ConnectionError("fixture failure")
        return [ResourceTemplate(name=name, uri_template="file:///{item}") for name in self.names]


class ReplayManager(MCPServerManager):
    fixtures: ClassVar[dict[str, Fixture]] = {}

    @override
    async def _create_mcp_client(
        self,
        server: MCPServer,
        mcp_auth_header: str | dict[str, str] | None = None,
        extra_headers: dict[str, str] | None = None,
        stdio_env: dict[str, str] | None = None,
        subject_token: str | None = None,
        user_api_key_auth: UserAPIKeyAuth | None = None,
        cred_provider: UpstreamCredentialProvider | None = None,
        raw_headers: Mapping[str, str] | None = None,
        client_ip: str | None = None,
        protocol_version_override: MCPUpstreamProtocol | None = None,
    ) -> MCPClient:
        fixture = self.fixtures[server.server_id]
        client = ReplayClient()
        client.names = fixture["names"]
        client.fail = fixture["fail"]
        return client


class Named(TypedDict):
    name: str


class Tools(TypedDict):
    tools: list[Named]


async def answer(value: Input) -> list[str]:
    gateway = GatewayOperations()
    context = prepare_context()
    match value["kind"]:
        case "tools":
            tools = await gateway.execute(ListToolsRequest(), context)
            decoded = TypeAdapter(Tools).validate_json(tools.model_dump_json())
            return [tool["name"] for tool in decoded["tools"]]
        case "prompts":
            prompts = await gateway.execute(ListPromptsRequest(), context)
            return [prompt.name for prompt in prompts.prompts]
        case "resources":
            resources = await gateway.execute(ListResourcesRequest(), context)
            return [resource.name for resource in resources.resources]
        case "templates":
            templates = await gateway.execute(ListResourceTemplatesRequest(), context)
            return [template.name for template in templates.resource_templates]


def run(value: Input) -> JsonValue:
    manager = global_mcp_server_manager
    previous_class = manager.__class__
    previous_config = manager.config_mcp_servers
    previous_registry = manager.registry
    ReplayManager.fixtures = {item["server"]["server_id"]: item for item in value["servers"]}
    configured = [
        TypeAdapter(MCPServer).validate_python(item["server"]) for item in value["servers"]
    ]
    for server in configured:
        server.allow_all_keys = True
    manager.__class__ = ReplayManager
    manager.config_mcp_servers = {server.server_id: server for server in configured}
    manager.registry = {}
    try:
        result = asyncio.run(answer(value))
        # LiteLLM derives the server order from a set, so both helper sides sort.
        ordered: list[str] = sorted(result)
        return TypeAdapter(JsonValue).validate_json(json.dumps(ordered))
    finally:
        manager.__class__ = previous_class
        manager.config_mcp_servers = previous_config
        manager.registry = previous_registry
        ReplayManager.fixtures = {}
