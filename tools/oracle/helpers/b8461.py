import asyncio
import json
from typing import Final, Literal, NotRequired, TypedDict

from fastapi import HTTPException
from litellm.experimental_mcp_client.client import MCPClient
from litellm.proxy._experimental.mcp_server import mcp_server_manager as manager
from litellm.proxy._experimental.mcp_server.outbound_credentials.types import AuthResolution
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from mcp.types import GetPromptRequestParams, GetPromptResult
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override


class Server(TypedDict):
    server_id: str
    name: str
    transport: Literal["stdio", "http"]
    command: NotRequired[str]
    args: NotRequired[list[str]]
    env: NotRequired[dict[str, str]]
    auth_type: NotRequired[str]
    is_byok: NotRequired[bool]
    authentication_token: NotRequired[str]
    upstream_token_header: NotRequired[str]
    aws_access_key_id: NotRequired[str]
    aws_secret_access_key: NotRequired[str]


class Input(TypedDict):
    server: Server
    enabled: bool
    override: str | None
    headers: dict[str, str]


class Output(TypedDict):
    status: int
    source: str
    env: dict[str, str] | None
    forwarded: dict[str, str]


class Recorder:
    def __init__(self, server_id: str) -> None:
        self.server_id = server_id
        self.source = AuthResolution.unresolved

    def __call__(self, server_id: str, source: AuthResolution) -> None:
        if server_id == self.server_id:
            self.source = source


class PreviewClient(MCPClient):
    @override
    async def get_prompt(
        self, get_prompt_request_params: GetPromptRequestParams
    ) -> GetPromptResult:
        env = None if self.stdio_config is None else self.stdio_config.get("env")
        return GetPromptResult(
            description=json.dumps(Preview(env=env, forwarded=self.extra_headers)),
            messages=[],
        )


class Preview(TypedDict):
    env: dict[str, str] | None
    forwarded: dict[str, str] | None


SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)
PREVIEW: Final[TypeAdapter[Preview]] = TypeAdapter(Preview)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


def run(value: Input) -> JsonValue:
    server = SERVER.validate_python(value["server"])
    recorder = Recorder(server.server_id)
    saved_client = manager.MCPClient  # type: ignore[attr-defined, misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L66
    saved_record = manager.record_auth_resolution  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L90
    manager.MCPClient = PreviewClient  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L66
    manager.record_auth_resolution = recorder  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L90
    try:
        result = asyncio.run(
            manager.MCPServerManager().get_prompt_from_server(
                server,
                None,
                "preview",
                mcp_auth_header=value["override"],
                extra_headers=value["headers"],
            )
        )
        description = result.description
        if description is None:
            raise ValueError("preview returned no environment")
        preview = PREVIEW.validate_json(description)
        forwarded = preview["forwarded"]
        output = Output(
            status=200,
            source=recorder.source.value,
            env=preview["env"],
            forwarded={} if forwarded is None else forwarded,
        )
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L4292
        output = Output(
            status=error.status_code, source=recorder.source.value, env=None, forwarded={},
        )
    finally:
        manager.MCPClient = saved_client  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L66
        manager.record_auth_resolution = saved_record  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/mcp_server_manager.py#L90
    return JSON.validate_json(json.dumps(output))
