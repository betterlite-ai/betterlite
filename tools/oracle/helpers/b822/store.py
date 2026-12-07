import copy
import sys
import types
from types import TracebackType
from typing import Final, TypedDict

import litellm
from pydantic import BaseModel

from .records import AgentRecord, GroupRecord, KeyRecord, McpRecord, TeamRecord
from .tables import AgentTable, GroupTable, KeyTable, McpTable, TeamTable
from .wire import Database, Tables

PROXY_MODULE: Final = "litellm.proxy.proxy_server"


class FakeState(TypedDict):
    groups: list[GroupRecord]
    teams: list[TeamRecord]
    keys: list[KeyRecord]
    agents: list[AgentRecord]
    mcp_servers: list[McpRecord]


class FakeDb:
    litellm_accessgrouptable: GroupTable
    litellm_teamtable: TeamTable
    litellm_verificationtoken: KeyTable
    litellm_agentstable: AgentTable
    litellm_mcpservertable: McpTable

    def __init__(self, database: Database | None) -> None:
        rows: Database = {} if database is None else database
        groups = rows.get("groups")
        teams = rows.get("teams")
        keys = rows.get("keys")
        agents = rows.get("agents")
        mcp_servers = rows.get("mcp_servers")
        self.litellm_accessgrouptable = GroupTable(
            [] if groups is None else [GroupRecord(row) for row in groups]
        )
        self.litellm_teamtable = TeamTable(
            [] if teams is None else [TeamRecord(row) for row in teams]
        )
        self.litellm_verificationtoken = KeyTable(
            [] if keys is None else [KeyRecord(row) for row in keys]
        )
        self.litellm_agentstable = AgentTable(
            [] if agents is None else [AgentRecord(row) for row in agents]
        )
        self.litellm_mcpservertable = McpTable(
            [] if mcp_servers is None else [McpRecord(row) for row in mcp_servers]
        )

    def tx(self) -> "FakeTx":
        state = self.capture()
        return FakeTx(self, state)

    def capture(self) -> FakeState:
        return {
            "groups": copy.deepcopy(self.litellm_accessgrouptable.rows),
            "teams": copy.deepcopy(self.litellm_teamtable.rows),
            "keys": copy.deepcopy(self.litellm_verificationtoken.rows),
            "agents": copy.deepcopy(self.litellm_agentstable.rows),
            "mcp_servers": copy.deepcopy(self.litellm_mcpservertable.rows),
        }

    def restore(self, state: FakeState) -> None:
        self.litellm_accessgrouptable.rows = state["groups"]
        self.litellm_teamtable.rows = state["teams"]
        self.litellm_verificationtoken.rows = state["keys"]
        self.litellm_agentstable.rows = state["agents"]
        self.litellm_mcpservertable.rows = state["mcp_servers"]


class FakeTx:
    def __init__(self, db: FakeDb, state: FakeState) -> None:
        self.db = db
        self.state = state

    async def __aenter__(self) -> FakeDb:
        return self.db

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_value: BaseException | None,
        traceback: TracebackType | None,
    ) -> bool:
        if exc_type is not None:
            self.db.restore(self.state)
        return False


class FakePrisma:
    def __init__(self, db: FakeDb) -> None:
        self.db = db


class FakeCache:
    async def async_get_cache(
        self,
        *,
        key: str,
        model_type: type[BaseModel] | None = None,
        parent_otel_span: None = None,
    ) -> None:
        ...

    async def async_set_cache(
        self,
        *,
        key: str,
        value: BaseModel,
        model_type: type[BaseModel] | None = None,
        ttl: float | None = None,
    ) -> None:
        ...

    def delete_cache(self, *, key: str) -> None:
        ...


class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None
        self.user_api_key_cache: FakeCache = FakeCache()
        self.proxy_logging_obj: None = None


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY
litellm.suppress_debug_info = True


def tables_of(db: FakeDb) -> Tables:
    group_rows = {row.access_group_id: row for row in db.litellm_accessgrouptable.rows}
    team_rows = {row.team_id: row for row in db.litellm_teamtable.rows}
    key_rows = {row.token: row for row in db.litellm_verificationtoken.rows}
    agent_rows = {row.agent_id: row for row in db.litellm_agentstable.rows}
    return {
        "groups": [group_rows[group_id].dict() for group_id in sorted(group_rows)],
        "teams": [team_rows[team_id].dict() for team_id in sorted(team_rows)],
        "keys": [key_rows[token].dict() for token in sorted(key_rows)],
        "agents": [agent_rows[agent_id].dict() for agent_id in sorted(agent_rows)],
    }
