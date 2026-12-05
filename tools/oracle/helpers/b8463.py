import asyncio
import json
from collections.abc import Mapping
from typing import Final, NotRequired, TypedDict

from litellm.experimental_mcp_client.client import MCPClient
from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.proxy._experimental.mcp_server.outbound_credentials.resolver import (
    UpstreamCredentialProvider,
)
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp import MCPUpstreamProtocol
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import Prompt
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override


class Server(TypedDict):
    server_id: str
    name: str
    transport: str
    server_name: NotRequired[str]
    auth_type: NotRequired[str]
    delegate_auth_to_upstream: NotRequired[bool]
    static_headers: NotRequired[dict[str, str]]


class Call(TypedDict):
    user: str
    key: str
    header: str | None
    extra: dict[str, str]
    prefix: bool


class Input(TypedDict):
    server: Server
    calls: list[Call]
    fail: bool


class ReplayClient(MCPClient):
    calls: int = 0
    fail: bool = False

    @override
    async def discovery_auth_fingerprint(self) -> str:
        return "fingerprint"

    @override
    async def list_prompts(self, *, raise_on_error: bool = False) -> list[Prompt]:
        self.calls += 1
        if self.fail and raise_on_error:
            raise ValueError("fixture failure")
        return [Prompt(name=f"item{self.calls}")]


class ReplayManager(MCPServerManager):
    client: ReplayClient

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
        return self.client


SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class FixedClock:
    def __call__(self) -> float:
        return 0.0


async def replay(value: Input) -> list[list[str]]:
    manager = ReplayManager(discovery_clock=FixedClock())
    manager.client = ReplayClient()
    manager.client.fail = value["fail"]
    server = SERVER.validate_python(value["server"])
    results: list[list[str]] = []
    for call in value["calls"]:
        auth = UserAPIKeyAuth(user_id=call["user"], api_key=call["key"])
        prompts = await manager.get_prompts_from_server(
            server,
            auth,
            mcp_auth_header=call["header"],
            extra_headers=call["extra"],
            add_prefix=call["prefix"],
        )
        results.append([prompt.name for prompt in prompts])
    return results


def run(value: Input) -> JsonValue:
    answer = asyncio.run(replay(value))
    return JSON.validate_json(json.dumps(answer))
