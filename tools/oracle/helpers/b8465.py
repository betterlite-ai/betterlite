import asyncio
import json
from functools import partial
from typing import Final, Never, NotRequired, TypedDict
from unittest.mock import AsyncMock

from litellm.proxy._experimental.mcp_server.mcp_server_manager import MCPServerManager
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException


class Server(TypedDict):
    server_id: str
    name: str
    transport: str
    alias: NotRequired[str]
    server_name: NotRequired[str]
    auth_type: NotRequired[str]
    extra_headers: NotRequired[list[str]]
    static_headers: NotRequired[dict[str, str]]
    delegate_auth_to_upstream: NotRequired[bool]
    oauth2_flow: NotRequired[str]
    client_id: NotRequired[str]
    client_secret: NotRequired[str]
    token_url: NotRequired[str]


class Input(TypedDict):
    servers: list[Server]
    owners: dict[str, str]
    server_name: str
    name: str
    global_header: str | None
    per_server: dict[str, dict[str, str]] | None
    oauth: dict[str, str] | None
    raw: dict[str, str]
    hook: dict[str, str] | None


class Output(TypedDict):
    status: int
    server_id: str | None
    headers: dict[str, str]


class CapturedError(Exception):
    def __init__(self, value: Output) -> None:
        super().__init__("captured upstream construction")
        self.value = value


async def capture(
    _manager: MCPServerManager,
    *,
    server: MCPServer,
    mcp_auth_header: str | dict[str, str] | None,
    extra_headers: dict[str, str] | None,
    stdio_env: dict[str, str] | None,
    subject_token: str | None,
    user_api_key_auth: UserAPIKeyAuth | None,
    raw_headers: dict[str, str] | None,
    client_ip: str | None,
) -> Never:
    del mcp_auth_header, stdio_env, subject_token, user_api_key_auth, raw_headers, client_ip
    raise CapturedError(
        Output(
            status=200,
            server_id=server.server_id,
            headers={} if extra_headers is None else extra_headers,
        ),
    )


class HookResult(TypedDict):
    extra_headers: dict[str, str] | None


JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)


def run(value: Input) -> JsonValue:
    manager = MCPServerManager.__new__(MCPServerManager)
    manager.registry = {}
    manager.config_mcp_servers = {
        entry["server_id"]: SERVER.validate_python(entry) for entry in value["servers"]
    }
    manager.tool_name_to_mcp_server_name_mapping = value["owners"]
    manager._create_mcp_client = partial(capture, manager)  # type: ignore[method-assign]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L4216-L4231
    manager.pre_call_tool_check = AsyncMock(return_value=HookResult(extra_headers=value["hook"]))  # type: ignore[method-assign]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L5793-L5806
    try:
        asyncio.run(
            manager.call_tool(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L6515-L6531
                value["server_name"],
                value["name"],
                {},
                mcp_auth_header=value["global_header"],
                mcp_server_auth_headers=value["per_server"],
                oauth2_headers=value["oauth"],
                raw_headers=value["raw"],
            ),
        )
    except CapturedError as captured:
        output = captured.value
    except ValueError:
        output = Output(status=400, server_id=None, headers={})
    except HTTPException as error:
        output = Output(
            status=error.status_code,
            server_id=None,
            headers={},
        )
    else:
        raise ValueError("upstream construction was not captured")
    return JSON.validate_json(json.dumps(output))
