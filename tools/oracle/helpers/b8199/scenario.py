from collections.abc import Mapping
from typing import ClassVar, Final, Literal, TypeVar

from fastapi import HTTPException
from litellm.experimental_mcp_client.client import MCPClient
from litellm.proxy._experimental.mcp_server.exceptions import MCPUpstreamAuthError
from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.proxy._experimental.mcp_server.outbound_credentials.resolver import (
    UpstreamCredentialProvider,
)
from litellm.proxy._experimental.mcp_server.utils import MCPMissingUserEnvVarsError
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp import MCPUpstreamProtocol
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import (
    BlobResourceContents,
    CallToolResult,
    GetPromptRequestParams,
    GetPromptResult,
    Prompt,
    PromptMessage,
    ReadResourceResult,
    Resource,
    ResourceTemplate,
    TextContent,
    TextResourceContents,
    Tool,
)
from pydantic import AnyUrl, TypeAdapter
from typing_extensions import override

from .contracts import Fixture, ToolSpec

Argument = TypeVar("Argument")
TOOL: Final[TypeAdapter[Tool]] = TypeAdapter(Tool)
Outcome = Literal["text", "http_403", "upstream_auth", "missing_env"]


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
        return [TOOL.validate_python(ToolSpec(name=name, inputSchema={})) for name in self.names]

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

    @override
    async def get_prompt(
        self, get_prompt_request_params: GetPromptRequestParams
    ) -> GetPromptResult:
        name = get_prompt_request_params.name
        return GetPromptResult(
            description="prompt",
            messages=[
                PromptMessage(
                    role="user",
                    content=TextContent(type="text", text=f"prompt/{name}"),
                )
            ],
        )

    @override
    async def read_resource(self, url: AnyUrl) -> ReadResourceResult:
        contents: list[TextResourceContents | BlobResourceContents] = [
            TextResourceContents(uri=str(url), text="body")
        ]
        return ReadResourceResult(contents=contents)


class ReplayManager(MCPServerManager):
    fixtures: ClassVar[dict[str, Fixture]] = {}
    outcome: ClassVar[Outcome] = "text"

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
        client = ReplayClient()
        fixture = self.fixtures[server.server_id]
        client.names = fixture["names"]
        client.fail = fixture["fail"]
        return client

    @override
    async def call_tool(
        self,
        server_name: str,
        name: str,
        arguments: dict[str, Argument],
        *_args: Argument,
        **_kwargs: Argument,
    ) -> CallToolResult:
        if self.outcome == "http_403":
            raise HTTPException(status_code=403, detail="denied")
        if self.outcome == "upstream_auth":
            raise MCPUpstreamAuthError(
                status_code=401,
                www_authenticate=None,
                server_name=server_name,
            )
        if self.outcome == "missing_env":
            raise MCPMissingUserEnvVarsError(
                server_id=server_name,
                server_name=server_name,
                missing=["TOKEN"],
                setup_url="https://setup.example/credentials",
            )
        return CallToolResult(
            content=[TextContent(type="text", text="called")],
            is_error=False,
        )
