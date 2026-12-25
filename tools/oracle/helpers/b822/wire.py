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


class TeamPayload(TypedDict):
    team_id: str
    team_alias: str | None
    access_group_ids: list[str]


class KeyRow(TypedDict):
    token: str
    access_group_ids: list[str]
    key_alias: NotRequired[str | None]


class KeyPayload(TypedDict):
    token: str
    access_group_ids: list[str]


class AgentRow(TypedDict):
    agent_id: str
    agent_name: str
    access_group_ids: list[str]


class AgentPayload(TypedDict):
    agent_id: str
    access_group_ids: list[str]


class McpRow(TypedDict):
    server_id: str
    alias: NotRequired[str | None]
    server_name: NotRequired[str | None]


class Database(TypedDict, total=False):
    groups: list[GroupRow]
    teams: list[TeamRow]
    keys: list[KeyRow]
    agents: list[AgentRow]
    mcp_servers: list[McpRow]


class Call(TypedDict):
    route: Literal["create", "update", "delete"]
    caller: Caller
    access_group_id: NotRequired[str]
    alias: NotRequired[bool]
    body: NotRequired[JsonValue]
    database: NotRequired[Database]


class Input(TypedDict):
    calls: list[Call]


class Tables(TypedDict):
    groups: list[GroupPayload]
    teams: list[TeamPayload]
    keys: list[KeyPayload]
    agents: list[AgentPayload]


class Answer(TypedDict):
    status: int
    body: JsonValue
    tables: Tables
