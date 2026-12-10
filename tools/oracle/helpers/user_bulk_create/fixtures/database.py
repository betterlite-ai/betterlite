from datetime import timedelta
from types import TracebackType
from typing import Self

from litellm.proxy._types import Member
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue

from user_bulk_create.fixtures.state import State
from user_bulk_create.fixtures.tables import Memberships, TeamRow, Teams, UserRepo


class Database(PrismaClient):
    def __init__(self, state: State) -> None:
        self.state = state
        self.litellm_teamtable = Teams(state)
        self.litellm_teammembership = Memberships(state)

    def tx(self, *, timeout: timedelta | None = None) -> Self:  # type: ignore[override]  # pyright: ignore[reportIncompatibleMethodOverride]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/utils.py#L4584
        del timeout
        return self

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(
        self,
        error_type: type[BaseException] | None,
        error: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        del error_type, error, traceback

    async def query_raw(self, query: str, team_id: str) -> list[JsonValue]:
        del query
        self.state.record(f"roster:{team_id}", "roster", team_id)
        return []


class TeamRepo:
    def __init__(self, state: State) -> None:
        self.state = state
        self.table = Teams(state)

    async def get_members_with_roles_locked(
        self, transaction: Database, team_id: str
    ) -> tuple[Member, ...] | None:
        del transaction
        for row in self.state.input_value["teams"]:
            if row["team_id"] == team_id:
                return tuple(TeamRow.model_validate(row).members_with_roles)
        return None


class NoOrgRoles:
    async def is_org_admin(self, user_id: str, organization_id: str) -> bool:
        del user_id, organization_id
        return False


class Repositories:
    def __init__(self, state: State) -> None:
        self.users = UserRepo(state)
        self.teams = TeamRepo(state)

    def user_repository(self, database: Database) -> UserRepo:
        del database
        return self.users

    def team_repository(self, database: Database) -> TeamRepo:
        del database
        return self.teams
