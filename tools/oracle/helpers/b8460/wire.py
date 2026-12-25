from typing import Final, TypedDict

from litellm.types.mcp_server.mcp_server_manager import MCPServer
from pydantic import JsonValue, TypeAdapter

SERVER: Final[TypeAdapter[MCPServer]] = TypeAdapter(MCPServer)


class Principal(TypedDict):
    api_key: str | None


class Materialized(TypedDict):
    name: str | None
    value: str | None


class Input(TypedDict):
    materialized: Materialized | None
    failure_status: int | None
    server: dict[str, JsonValue]
    headers: list[tuple[str, str]]
    header_name: str
    auth: Principal | None
    oauth2: dict[str, str] | None
    byok: str | None
    per_server: dict[str, str | dict[str, str]]
    selected: str | dict[str, str] | None
    subject: str | None
    scope: list[dict[str, JsonValue]] | None
