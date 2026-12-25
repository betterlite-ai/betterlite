from litellm.types.access_group import AccessGroupCreateRequest

from .records import (
    AgentById,
    AgentFindManyWhere,
    AgentRecord,
    GroupCreate,
    GroupPatch,
    GroupRecord,
    GroupWhere,
    KeyById,
    KeyFindManyWhere,
    KeyRecord,
    McpRecord,
    McpWhere,
    MembershipData,
    TeamById,
    TeamFindManyWhere,
    TeamRecord,
    created_row,
    patch_group,
)


class GroupTable:
    def __init__(self, rows: list[GroupRecord]) -> None:
        self.rows = rows

    async def find_unique(self, *, where: GroupWhere) -> GroupRecord | None:
        group_id = where.get("access_group_id")
        if group_id is not None:
            for row in self.rows:
                if row.access_group_id == group_id:
                    return row
            return None
        name = where.get("access_group_name")
        if name is None:
            raise ValueError("an access group lookup names its id or its name")
        for row in self.rows:
            if row.access_group_name == name:
                return row
        return None

    async def create(self, *, data: GroupCreate) -> GroupRecord:
        request = AccessGroupCreateRequest.model_validate(data)
        record = GroupRecord(created_row(request, data["created_by"], data["updated_by"]))
        self.rows.append(record)
        return record

    async def update(self, *, where: GroupWhere, data: GroupPatch) -> GroupRecord:
        group_id = where.get("access_group_id")
        if group_id is None:
            raise ValueError("an access group update names its id")
        for row in self.rows:
            if row.access_group_id == group_id:
                patch_group(row, data)
                return row
        raise ValueError(f"no access group row for {group_id}")

    async def delete(self, *, where: GroupWhere) -> None:
        group_id = where.get("access_group_id")
        if group_id is None:
            raise ValueError("an access group delete names its id")
        remaining = [row for row in self.rows if row.access_group_id != group_id]
        if len(remaining) == len(self.rows):
            raise ValueError(f"no access group row for {group_id}")
        self.rows = remaining


class TeamTable:
    def __init__(self, rows: list[TeamRecord]) -> None:
        self.rows = rows

    async def find_unique(self, *, where: TeamById) -> TeamRecord | None:
        team_id = where["team_id"]
        for row in self.rows:
            if row.team_id == team_id:
                return row
        return None

    async def find_many(self, *, where: TeamFindManyWhere) -> list[TeamRecord]:
        or_filter = where.get("OR")
        if or_filter is not None:
            carrying, listed = or_filter
            groups = carrying["access_group_ids"]["hasSome"]
            team_ids = listed["team_id"]["in"]
            return [
                row
                for row in self.rows
                if row.team_id in team_ids
                or any(group in row.access_group_ids for group in groups)
            ]
        carrying_filter = where.get("access_group_ids")
        if carrying_filter is not None:
            groups = carrying_filter["hasSome"]
            return [
                row
                for row in self.rows
                if any(group in row.access_group_ids for group in groups)
            ]
        listed_filter = where.get("team_id")
        if listed_filter is not None:
            team_ids = listed_filter["in"]
            return [row for row in self.rows if row.team_id in team_ids]
        raise ValueError("a team query names one filter")

    async def update(self, *, where: TeamById, data: MembershipData) -> None:
        team_id = where["team_id"]
        for row in self.rows:
            if row.team_id == team_id:
                row.access_group_ids = list(data["access_group_ids"])
                return
        raise ValueError(f"no team row for {team_id}")


class KeyTable:
    def __init__(self, rows: list[KeyRecord]) -> None:
        self.rows = rows

    async def find_unique(self, *, where: KeyById) -> KeyRecord | None:
        token = where["token"]
        for row in self.rows:
            if row.token == token:
                return row
        return None

    async def find_many(self, *, where: KeyFindManyWhere) -> list[KeyRecord]:
        carrying_filter = where.get("access_group_ids")
        if carrying_filter is not None:
            groups = carrying_filter["hasSome"]
            return [
                row
                for row in self.rows
                if any(group in row.access_group_ids for group in groups)
            ]
        listed_filter = where.get("token")
        if listed_filter is not None:
            tokens = listed_filter["in"]
            return [row for row in self.rows if row.token in tokens]
        raise ValueError("a key query names one filter")

    async def update(self, *, where: KeyById, data: MembershipData) -> None:
        token = where["token"]
        for row in self.rows:
            if row.token == token:
                row.access_group_ids = list(data["access_group_ids"])
                return
        raise ValueError(f"no key row for {token}")


class AgentTable:
    def __init__(self, rows: list[AgentRecord]) -> None:
        self.rows = rows

    async def find_many(self, *, where: AgentFindManyWhere) -> list[AgentRecord]:
        carrying_filter = where.get("access_group_ids")
        listed_filter = where.get("agent_id")
        if carrying_filter is None and listed_filter is None:
            raise ValueError("an agent query names one filter")
        found: list[AgentRecord] = []
        if carrying_filter is not None:
            groups = set(carrying_filter["hasSome"])
            found.extend(row for row in self.rows if groups.intersection(row.access_group_ids))
        if listed_filter is not None:
            agent_ids = set(listed_filter["in"])
            found.extend(row for row in self.rows if row.agent_id in agent_ids)
        return found

    async def update(self, *, where: AgentById, data: MembershipData) -> None:
        agent_id = where["agent_id"]
        for row in self.rows:
            if row.agent_id == agent_id:
                row.access_group_ids = list(data["access_group_ids"])
                return
        raise ValueError(f"no agent row for {agent_id}")


class McpTable:
    def __init__(self, rows: list[McpRecord]) -> None:
        self.rows = rows

    async def find_many(self, *, where: McpWhere) -> list[McpRecord]:
        wanted = where["server_id"]["in"]
        return [row for row in self.rows if row.server_id in wanted]
