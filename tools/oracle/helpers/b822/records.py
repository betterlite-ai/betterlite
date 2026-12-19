from collections.abc import Sequence
from typing import Final, TypedDict

from litellm.types.access_group import AccessGroupCreateRequest

from .wire import (
    AgentPayload,
    AgentRow,
    GroupPayload,
    GroupRow,
    KeyPayload,
    KeyRow,
    McpRow,
    TeamPayload,
    TeamRow,
)

CREATED_ID: Final = "created-group"
CREATED_AT: Final = "2024-01-01T00:00:00"
UPDATED_AT: Final = "2024-01-02T00:00:00"


InFilter = TypedDict("InFilter", {"in": Sequence[str]})


class HasSomeFilter(TypedDict):
    hasSome: Sequence[str]


class GroupWhere(TypedDict, total=False):
    access_group_id: str
    access_group_name: str


class TeamById(TypedDict):
    team_id: str


class TeamCarryingWhere(TypedDict):
    access_group_ids: HasSomeFilter


class TeamListedWhere(TypedDict):
    team_id: InFilter


class TeamFindManyWhere(TypedDict, total=False):
    team_id: InFilter
    access_group_ids: HasSomeFilter
    OR: tuple[TeamCarryingWhere, TeamListedWhere]


class KeyById(TypedDict):
    token: str


class KeyFindManyWhere(TypedDict, total=False):
    token: InFilter
    access_group_ids: HasSomeFilter


class AgentById(TypedDict):
    agent_id: str


class AgentFindManyWhere(TypedDict, total=False):
    agent_id: InFilter
    access_group_ids: HasSomeFilter


class McpWhere(TypedDict):
    server_id: InFilter


class MembershipData(TypedDict):
    access_group_ids: Sequence[str]


class GroupCreate(TypedDict):
    access_group_name: str
    description: str | None
    access_model_names: list[str]
    access_mcp_server_ids: list[str]
    access_agent_ids: list[str]
    assigned_team_ids: list[str]
    assigned_key_ids: list[str]
    created_by: str | None
    updated_by: str | None


class GroupPatch(TypedDict, total=False):
    access_group_name: str
    description: str | None
    access_model_names: list[str]
    access_mcp_server_ids: list[str]
    access_agent_ids: list[str]
    assigned_team_ids: list[str]
    assigned_key_ids: list[str]
    updated_by: str | None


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

    def dict(self) -> TeamPayload:
        return {
            "team_id": self.team_id,
            "team_alias": self.team_alias,
            "access_group_ids": self.access_group_ids,
        }


class KeyRecord:
    token: str
    key_alias: str | None
    access_group_ids: list[str]

    def __init__(self, row: KeyRow) -> None:
        self.token = row["token"]
        self.key_alias = row.get("key_alias")
        self.access_group_ids = row["access_group_ids"]

    def dict(self) -> KeyPayload:
        return {
            "token": self.token,
            "access_group_ids": self.access_group_ids,
        }


class AgentRecord:
    agent_id: str
    agent_name: str
    access_group_ids: list[str]

    def __init__(self, row: AgentRow) -> None:
        self.agent_id = row["agent_id"]
        self.agent_name = row["agent_name"]
        self.access_group_ids = row["access_group_ids"]

    def dict(self) -> AgentPayload:
        return {
            "agent_id": self.agent_id,
            "access_group_ids": self.access_group_ids,
        }


class McpRecord:
    server_id: str
    alias: str | None
    server_name: str | None

    def __init__(self, row: McpRow) -> None:
        self.server_id = row["server_id"]
        self.alias = row.get("alias")
        self.server_name = row.get("server_name")


def as_list(values: list[str] | None) -> list[str]:
    if values is None:
        return []
    return values


def created_row(
    request: AccessGroupCreateRequest,
    created_by: str | None,
    updated_by: str | None,
) -> GroupRow:
    return GroupRow(
        access_group_id=CREATED_ID,
        access_group_name=request.access_group_name,
        description=request.description,
        access_model_names=as_list(request.access_model_names),
        access_mcp_server_ids=as_list(request.access_mcp_server_ids),
        access_agent_ids=as_list(request.access_agent_ids),
        assigned_team_ids=as_list(request.assigned_team_ids),
        assigned_key_ids=as_list(request.assigned_key_ids),
        created_at=CREATED_AT,
        created_by=created_by,
        updated_at=CREATED_AT,
        updated_by=updated_by,
    )


def patch_group(row: GroupRecord, data: GroupPatch) -> None:
    name = data.get("access_group_name")
    if name is not None:
        row.access_group_name = name
    if "description" in data:
        row.description = data["description"]
    models = data.get("access_model_names")
    if models is not None:
        row.access_model_names = models
    mcp_servers = data.get("access_mcp_server_ids")
    if mcp_servers is not None:
        row.access_mcp_server_ids = mcp_servers
    agents = data.get("access_agent_ids")
    if agents is not None:
        row.access_agent_ids = agents
    team_ids = data.get("assigned_team_ids")
    if team_ids is not None:
        row.assigned_team_ids = team_ids
    key_ids = data.get("assigned_key_ids")
    if key_ids is not None:
        row.assigned_key_ids = key_ids
    row.updated_by = data.get("updated_by")
    row.updated_at = UPDATED_AT
