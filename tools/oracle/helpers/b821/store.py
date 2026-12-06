import sys
import types
from typing import Final, TypedDict

import litellm

from .wire import (
    AgentRow,
    Database,
    GroupPayload,
    GroupRow,
    KeyRow,
    McpRow,
    TeamRow,
)

PROXY_MODULE: Final = "litellm.proxy.proxy_server"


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

    def __lt__(self, other: "GroupRecord") -> bool:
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
            if any(group in row.access_group_ids for group in groups) or row.team_id in team_ids
        ]


class McpTable:
    def __init__(self, rows: list[McpRecord]) -> None:
        self.rows = rows

    async def find_many(self, *, where: dict[str, dict[str, tuple[str, ...]]]) -> list[McpRecord]:
        wanted = where["server_id"]["in"]
        return [row for row in self.rows if row.server_id in wanted]


class AgentTable:
    def __init__(self, rows: list[AgentRecord]) -> None:
        self.rows = rows

    async def find_many(self, *, where: dict[str, dict[str, tuple[str, ...]]]) -> list[AgentRecord]:
        wanted = where["agent_id"]["in"]
        return [row for row in self.rows if row.agent_id in wanted]


class KeyTable:
    def __init__(self, rows: list[KeyRecord]) -> None:
        self.rows = rows

    async def find_many(self, *, where: dict[str, dict[str, tuple[str, ...]]]) -> list[KeyRecord]:
        wanted = where["token"]["in"]
        return [row for row in self.rows if row.token in wanted]


class FakeDb:
    def __init__(self, database: Database) -> None:
        groups = database.get("groups")
        teams = database.get("teams")
        mcp_servers = database.get("mcp_servers")
        agents = database.get("agents")
        keys = database.get("keys")
        self.litellm_accessgrouptable = GroupTable(
            [] if groups is None else [GroupRecord(row) for row in groups]
        )
        self.litellm_teamtable = TeamTable(
            [] if teams is None else [TeamRecord(row) for row in teams]
        )
        self.litellm_mcpservertable = McpTable(
            [] if mcp_servers is None else [McpRecord(row) for row in mcp_servers]
        )
        self.litellm_agentstable = AgentTable(
            [] if agents is None else [AgentRecord(row) for row in agents]
        )
        self.litellm_verificationtoken = KeyTable(
            [] if keys is None else [KeyRecord(row) for row in keys]
        )


class FakePrisma:
    def __init__(self, database: Database) -> None:
        self.db = FakeDb(database)


class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY
litellm.suppress_debug_info = True
