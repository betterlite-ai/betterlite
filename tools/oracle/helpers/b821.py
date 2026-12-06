import sys
import types
from collections.abc import Awaitable, Callable
from typing import Final, Literal, NotRequired, TypeAlias, TypedDict, TypeVar, overload

import litellm
from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints.access_group_endpoints import router
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

LIST_PATH: Final = "/v1/access_group"
UNIFIED_LIST_PATH: Final = "/v1/unified_access_group"
GET_PATH: Final = "/v1/access_group"
UNIFIED_GET_PATH: Final = "/v1/unified_access_group"
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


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


class GroupRecord:
    access_group_id: str
    access_group_name: str
    access_model_names: list[str]
    access_mcp_server_ids: list[str]
    access_agent_ids: list[str]
    assigned_team_ids: list[str]
    assigned_key_ids: list[str]
    created_at: str
    description: str | None
    created_by: str | None
    updated_at: str
    updated_by: str | None

    def __init__(self, row: GroupRow) -> None:
        self.access_group_id = row["access_group_id"]
        self.access_group_name = row["access_group_name"]
        self.access_model_names = row["access_model_names"]
        self.access_mcp_server_ids = row["access_mcp_server_ids"]
        self.access_agent_ids = row["access_agent_ids"]
        self.assigned_team_ids = row["assigned_team_ids"]
        self.assigned_key_ids = row["assigned_key_ids"]
        self.created_at = row["created_at"]
        self.description = row.get("description")
        self.created_by = row.get("created_by")
        self.updated_at = row["updated_at"]
        self.updated_by = row.get("updated_by")

    def __lt__(self, other: GroupRecord) -> bool:
        return self.created_at < other.created_at

    def dict(self) -> GroupPayload:
        return {
            "access_group_id": self.access_group_id,
            "access_group_name": self.access_group_name,
            "description": self.description,
            "access_model_names": self.access_model_names,
            "access_mcp_server_ids": self.access_mcp_server_ids,
            "access_agent_ids": self.access_agent_ids,
            "assigned_team_ids": self.assigned_team_ids,
            "assigned_key_ids": self.assigned_key_ids,
            "created_at": self.created_at,
            "created_by": self.created_by,
            "updated_at": self.updated_at,
            "updated_by": self.updated_by,
        }


class TeamRecord:
    team_id: str
    team_alias: str | None
    access_group_ids: list[str]

    def __init__(self, row: TeamRow) -> None:
        self.team_id = row["team_id"]
        self.team_alias = row.get("team_alias")
        self.access_group_ids = row["access_group_ids"]


class McpRecord:
    server_id: str
    alias: str | None
    server_name: str | None

    def __init__(self, row: McpRow) -> None:
        self.server_id = row["server_id"]
        self.alias = row.get("alias")
        self.server_name = row.get("server_name")


class AgentRecord:
    agent_id: str
    agent_name: str

    def __init__(self, row: AgentRow) -> None:
        self.agent_id = row["agent_id"]
        self.agent_name = row["agent_name"]


class KeyRecord:
    token: str
    key_alias: str | None

    def __init__(self, row: KeyRow) -> None:
        self.token = row["token"]
        self.key_alias = row.get("key_alias")


class GroupTable:
    def __init__(self, rows: list[GroupRecord]) -> None:
        self.rows = rows

    async def find_many(self, *, order: dict[str, str]) -> list[GroupRecord]:
        if order.get("created_at") == "desc":
            return sorted(self.rows, reverse=True)
        return self.rows

    async def find_unique(self, *, where: dict[str, str]) -> GroupRecord | None:
        for row in self.rows:
            if row.access_group_id == where["access_group_id"]:
                return row
        return None


class TeamCarryingWhere(TypedDict):
    access_group_ids: dict[str, tuple[str, ...]]


class TeamListedWhere(TypedDict):
    team_id: dict[str, tuple[str, ...]]


class TeamWhere(TypedDict):
    OR: tuple[TeamCarryingWhere, TeamListedWhere]


class TeamTable:
    def __init__(self, rows: list[TeamRecord]) -> None:
        self.rows = rows

    async def find_many(self, *, where: TeamWhere) -> list[TeamRecord]:
        carrying, listed = where["OR"]
        groups = carrying["access_group_ids"]["hasSome"]
        team_ids = listed["team_id"]["in"]
        return [
            row
            for row in self.rows
            if any(group in row.access_group_ids for group in groups)
            or row.team_id in team_ids
        ]


class McpTable:
    def __init__(self, rows: list[McpRecord]) -> None:
        self.rows = rows

    async def find_many(
        self, *, where: dict[str, dict[str, tuple[str, ...]]]
    ) -> list[McpRecord]:
        wanted = where["server_id"]["in"]
        return [row for row in self.rows if row.server_id in wanted]


class AgentTable:
    def __init__(self, rows: list[AgentRecord]) -> None:
        self.rows = rows

    async def find_many(
        self, *, where: dict[str, dict[str, tuple[str, ...]]]
    ) -> list[AgentRecord]:
        wanted = where["agent_id"]["in"]
        return [row for row in self.rows if row.agent_id in wanted]


class KeyTable:
    def __init__(self, rows: list[KeyRecord]) -> None:
        self.rows = rows

    async def find_many(
        self, *, where: dict[str, dict[str, tuple[str, ...]]]
    ) -> list[KeyRecord]:
        wanted = where["token"]["in"]
        return [row for row in self.rows if row.token in wanted]


class FakeDb:
    def __init__(self, database: Database) -> None:
        self.litellm_accessgrouptable = GroupTable(
            [GroupRecord(row) for row in database.get("groups", [])]
        )
        self.litellm_teamtable = TeamTable(
            [TeamRecord(row) for row in database.get("teams", [])]
        )
        self.litellm_mcpservertable = McpTable(
            [McpRecord(row) for row in database.get("mcp_servers", [])]
        )
        self.litellm_agentstable = AgentTable(
            [AgentRecord(row) for row in database.get("agents", [])]
        )
        self.litellm_verificationtoken = KeyTable(
            [KeyRecord(row) for row in database.get("keys", [])]
        )


class FakePrisma:
    def __init__(self, database: Database) -> None:
        self.db = FakeDb(database)


# the proxy module both endpoints read their database from
class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


# the lookup FastAPI makes for the key check, answered for every callback the routes declare
class Overrides(dict[AuthCheck, AuthAnswer]):
    def __init__(self, answer: AuthAnswer) -> None:
        super().__init__()
        self.answer = answer

    def __bool__(self) -> bool:
        return True

    @overload
    def get(self, key: AuthCheck, default: None = None, /) -> AuthAnswer | None: ...

    @overload
    def get(self, key: AuthCheck, default: AuthAnswer, /) -> AuthAnswer: ...

    @overload
    def get(self, key: AuthCheck, default: _Default, /) -> AuthAnswer | _Default: ...

    @override
    def get(self, key: AuthCheck, default: _Default | None = None, /) -> AuthAnswer | _Default:
        del key, default
        return self.answer


# the management routes with the call's caller in place of the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def caller_of(caller: Caller) -> UserAPIKeyAuth:
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=LitellmUserRoles(caller["user_role"]),
    )


def path_for(call: Call) -> str:
    alias = call.get("alias", False)
    if call["route"] == "list":
        return UNIFIED_LIST_PATH if alias else LIST_PATH
    access_group_id = call.get("access_group_id")
    if access_group_id is None:
        raise ValueError("a get call names an access group id")
    prefix = UNIFIED_GET_PATH if alias else GET_PATH
    return f"{prefix}/{access_group_id}"


def ask(caller: UserAPIKeyAuth, url: str) -> Answer:
    client = TestClient(App(caller), raise_server_exceptions=False)
    response = client.get(url)
    return {"status": response.status_code, "body": BODY.validate_json(response.content)}


def answer_for(call: Call) -> Answer:
    caller = caller_of(call["caller"])
    database = call.get("database")
    PROXY.prisma_client = None if database is None else FakePrisma(database)
    return ask(caller, path_for(call))


def run(input_value: Input) -> list[Answer]:
    litellm.suppress_debug_info = True
    return [answer_for(call) for call in input_value["calls"]]
