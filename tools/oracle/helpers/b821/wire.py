from collections.abc import Awaitable, Callable
from typing import Literal, NotRequired, TypeAlias, TypedDict

from fastapi import Request
from litellm.proxy._types import UserAPIKeyAuth
from pydantic import JsonValue

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]


class Caller(TypedDict):
    user_id: str
    user_role: str


class GroupRow(TypedDict):
    access_group_id: str
    access_group_name: str
    access_model_names: list[str]
    access_mcp_server_ids: list[str]
    access_agent_ids: list[str]
    assigned_team_ids: list[str]
    assigned_key_ids: list[str]
    created_at: str
    updated_at: str
    description: NotRequired[str | None]
    created_by: NotRequired[str | None]
    updated_by: NotRequired[str | None]


class GroupPayload(TypedDict):
    access_group_id: str
    access_group_name: str
    description: str | None
    access_model_names: list[str]
    access_mcp_server_ids: list[str]
    access_agent_ids: list[str]
    assigned_team_ids: list[str]
    assigned_key_ids: list[str]
    created_at: str
    created_by: str | None
    updated_at: str
    updated_by: str | None


class TeamRow(TypedDict):
    team_id: str
    access_group_ids: list[str]
    team_alias: NotRequired[str | None]


class McpRow(TypedDict):
    server_id: str
    alias: NotRequired[str | None]
    server_name: NotRequired[str | None]


class AgentRow(TypedDict):
    agent_id: str
    agent_name: str


class KeyRow(TypedDict):
    token: str
    key_alias: NotRequired[str | None]


class Database(TypedDict, total=False):
    groups: list[GroupRow]
    teams: list[TeamRow]
    mcp_servers: list[McpRow]
    agents: list[AgentRow]
    keys: list[KeyRow]


class Call(TypedDict):
    route: Literal["list", "get"]
    caller: Caller
    access_group_id: NotRequired[str]
    alias: NotRequired[bool]
    database: NotRequired[Database]


class Input(TypedDict):
    calls: list[Call]


class Answer(TypedDict):
    status: int
    body: JsonValue
