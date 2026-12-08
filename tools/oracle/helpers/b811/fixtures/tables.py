from collections.abc import Mapping, Sequence
from datetime import datetime
from types import TracebackType

from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import (
    LiteLLM_UserTable,
    LiteLLM_VerificationToken,
    LitellmTableNames,
)
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.utils import PrismaClient
from pydantic import BaseModel, ConfigDict, JsonValue

from .types import (
    EMAIL_WHERE,
    JSON,
    TEAM_ID_WHERE,
    TEAM_IN_WHERE,
    TEXT,
    TEXT_OR_NONE,
    AuditRecord,
)
from .world import AuditRow, World


class RawTeamRow(BaseModel):
    """The re-read row Prisma hands get_data: Json columns stay plain JSON, so exclude_none only drops top-level nulls."""

    model_config = ConfigDict(extra="allow")


class TeamTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def find_unique(
        self, where: Mapping[str, JsonValue], include: Mapping[str, JsonValue] | None = None
    ) -> LiteLLM_TeamTable | RawTeamRow | None:
        team_id = TEAM_ID_WHERE.validate_python(where)["team_id"]
        if include is None:
            self.world.events.append(f"read:{team_id}")
            return self.world.teams.get(team_id)
        self.world.events.append(f"audit_read:{team_id}")
        team = self.world.audit_view(team_id)
        if team is None:
            return None
        return RawTeamRow.model_validate(team.model_dump(mode="json"))


class KeysTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def find_many(
        self,
        where: Mapping[str, JsonValue],
        take: int | None = None,
        skip: int | None = None,
        order: Mapping[str, JsonValue] | None = None,
    ) -> list[LiteLLM_VerificationToken]:
        del take, skip, order
        team_ids = TEAM_IN_WHERE.validate_python(where)["team_id"]["in"]
        self.world.events.append(f"keys:{','.join(team_ids)}")
        return [key for key in self.world.keys if key.team_id in team_ids]

    async def delete_many(self, where: Mapping[str, JsonValue]) -> int:
        team_ids = TEAM_IN_WHERE.validate_python(where)["team_id"]["in"]
        self.world.events.append(f"key_delete:{','.join(team_ids)}")
        before = len(self.world.keys)
        self.world.keys = [key for key in self.world.keys if key.team_id not in team_ids]
        return before - len(self.world.keys)


class ArchiveTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def create_many(self, data: Sequence[Mapping[str, JsonValue | datetime]]) -> int:
        team_ids: list[str] = []
        for record in data:
            team_ids.append(TEXT.validate_python(record["team_id"]))
            self.world.archives.append(record)
        self.world.events.append(f"archive:{','.join(team_ids)}")
        return len(data)


class KeyArchiveTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def create_many(self, data: Sequence[Mapping[str, JsonValue | datetime]]) -> int:
        tokens: list[str] = []
        for record in data:
            tokens.append(TEXT.validate_python(record["token"]))
        self.world.key_archives.extend(tokens)
        self.world.events.append(f"key_archive:{','.join(tokens)}")
        return len(data)


class MembershipsTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def delete_many(self, where: Mapping[str, JsonValue]) -> int:
        team_ids = TEAM_IN_WHERE.validate_python(where)["team_id"]["in"]
        self.world.events.append(f"membership_delete:{','.join(team_ids)}")
        before = len(self.world.memberships)
        self.world.remove_memberships(team_ids)
        return before - len(self.world.memberships)


class UsersTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def find_many(
        self,
        where: Mapping[str, JsonValue],
        take: int | None = None,
        skip: int | None = None,
        order: Mapping[str, JsonValue] | None = None,
    ) -> list[LiteLLM_UserTable]:
        del take, skip, order
        requested = EMAIL_WHERE.validate_python(where)["user_email"]["in"]
        self.world.events.append(f"email_lookup:{','.join(requested)}")
        wanted = {email.lower() for email in requested}
        found: list[LiteLLM_UserTable] = []
        for user in self.world.users:
            email = user.user_email
            if email is not None and email.lower() in wanted:
                found.append(user)
        return found


class AuditTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def create(self, data: Mapping[str, JsonValue | datetime]) -> None:
        if data["table_name"] == LitellmTableNames.TEAM_TABLE_NAME:
            object_id = TEXT.validate_python(data["object_id"])
            record: AuditRecord = {
                "object_id": object_id,
                "changed_by": TEXT_OR_NONE.validate_python(data.get("changed_by")),
                "changed_by_api_key": TEXT_OR_NONE.validate_python(data.get("changed_by_api_key")),
                "before_value": JSON.validate_python(data.get("before_value")),
                "updated_values": JSON.validate_python(data.get("updated_values")),
            }
            self.world.audits.append(AuditRow(object_id, record))
            return
        self.world.key_audits.append(TEXT.validate_python(data["object_id"]))


class TxTeamTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def delete_many(self, where: Mapping[str, JsonValue]) -> int:
        team_ids = TEAM_IN_WHERE.validate_python(where)["team_id"]["in"]
        self.world.events.append(f"final_delete:{','.join(team_ids)}")
        self.world.remove_teams(team_ids)
        return len(team_ids)


class TxMembershipsTable:
    def __init__(self, world: World) -> None:
        self.world = world

    async def delete_many(self, where: Mapping[str, JsonValue]) -> int:
        team_ids = TEAM_IN_WHERE.validate_python(where)["team_id"]["in"]
        self.world.events.append(f"final_membership_delete:{','.join(team_ids)}")
        before = len(self.world.memberships)
        self.world.remove_memberships(team_ids)
        return before - len(self.world.memberships)


class FakeTransaction:
    def __init__(self, world: World, final: bool) -> None:
        self.world = world
        self.final = final
        self.started = False
        self.litellm_teamtable = TxTeamTable(world)
        self.litellm_teammembership = TxMembershipsTable(world)

    async def __aenter__(self) -> "FakeTransaction":
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_value: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        del exc_type, exc_value, traceback

    async def query_raw(self, query: str, *args: JsonValue) -> list[dict[str, JsonValue]]:
        del query
        team_id = TEXT.validate_python(args[0])
        if self.final:
            self.world.events.append(f"final_lock:{team_id}")
        elif not self.started:
            self.started = True
            self.world.events.append(f"sync:{team_id}")
        return []

    async def execute_raw(self, query: str, *args: JsonValue) -> int:
        del query
        team_id = TEXT.validate_python(args[0])
        self.world.events.append(f"final_user_sweep:{team_id}")
        self.world.remove_team_from_users(team_id)
        return 0


class Db(PrismaWrapper):
    def __init__(self, world: World) -> None:
        self.world = world
        self.litellm_teamtable = TeamTable(world)
        self.litellm_verificationtoken = KeysTable(world)
        self.litellm_deletedteamtable = ArchiveTable(world)
        self.litellm_deletedverificationtoken = KeyArchiveTable(world)
        self.litellm_teammembership = MembershipsTable(world)
        self.litellm_usertable = UsersTable(world)
        self.litellm_auditlog = AuditTable(world)
        self.transactions = 0

    async def execute_raw(self, query: str, *args: JsonValue) -> int:
        del query
        team_id = TEXT.validate_python(args[0])
        self.world.events.append(f"user_sweep:{team_id}")
        self.world.remove_team_from_users(team_id)
        return 0

    def tx(self, *, timeout: JsonValue = None) -> FakeTransaction:
        del timeout
        self.transactions += 1
        return FakeTransaction(self.world, self.transactions == 1)


class Client(PrismaClient):
    def __init__(self, db: Db) -> None:
        self.db = db
