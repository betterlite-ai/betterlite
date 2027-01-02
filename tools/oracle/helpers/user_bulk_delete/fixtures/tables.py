import json
from collections.abc import Collection, Mapping, Sequence
from datetime import timedelta
from types import TracebackType
from typing import Final, Self, TypedDict

from litellm.models.team import Member
from litellm.models.team_membership import LiteLLM_TeamMembership
from litellm.models.user import LiteLLM_UserTable
from litellm.models.verification_token import LiteLLM_VerificationToken
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter

MISSING_ROW: Final = "the stored row selected by the bulk delete is missing"


class JwtSeed(TypedDict):
    token: str
    jwt_issuer: str
    jwt_claim_name: str
    jwt_claim_value: str


class Seed(TypedDict):
    org_memberships: list[dict[str, JsonValue]]
    users: list[LiteLLM_UserTable]
    team_memberships: list[LiteLLM_TeamMembership]
    teams: list[dict[str, JsonValue]]
    team_tokens: list[LiteLLM_VerificationToken]
    user_tokens: list[LiteLLM_VerificationToken]
    jwt_mappings: list[JwtSeed]
    gone_rosters: list[str]


class TeamUserFilter(TypedDict):
    team_id: str
    user_id: dict[str, Sequence[str]]


IN_FILTER: Final = TypeAdapter(dict[str, dict[str, Sequence[str]]])
USER_OR_FILTER: Final = TypeAdapter(dict[str, list[dict[str, dict[str, Sequence[str]]]]])
TEAM_USER_FILTER: Final = TypeAdapter(TeamUserFilter)
ORG_ADMIN_FILTER: Final = TypeAdapter(dict[str, str])
MEMBERS: Final = TypeAdapter(list[Member])
SEED: Final = TypeAdapter(Seed)


class GrantRow:
    def __init__(self, row: dict[str, JsonValue]) -> None:
        self.user_id = row["user_id"]
        self.organization_id = row["organization_id"]
        self.user_role = row["user_role"]


class MappingRow:
    def __init__(self, row: JwtSeed) -> None:
        self.token = row["token"]
        self.jwt_issuer = row["jwt_issuer"]
        self.jwt_claim_name = row["jwt_claim_name"]
        self.jwt_claim_value = row["jwt_claim_value"]


class TeamRow:
    def __init__(self, row: dict[str, JsonValue]) -> None:
        self.team_id = row["team_id"]
        self.members = MEMBERS.validate_python(row["members"])


class FakeUserTable:
    def __init__(
        self, rows: list[LiteLLM_UserTable], effects: list[str], failures: Collection[str]
    ) -> None:
        self.rows = rows
        self.effects = effects
        self.failures = failures

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[LiteLLM_UserTable]:
        if "OR" in where:
            wanted: set[str] = set()
            for clause in USER_OR_FILTER.validate_python(where)["OR"]:
                for values in clause.values():
                    wanted.update(values["in"])
        else:
            wanted = set(IN_FILTER.validate_python(where)["user_id"]["in"])
        return [row for row in self.rows if row.user_id in wanted or row.user_email in wanted]

    async def update(
        self, *, where: dict[str, JsonValue], data: dict[str, JsonValue]
    ) -> LiteLLM_UserTable:
        teams = IN_FILTER.validate_python(data)["teams"]["set"]
        self.effects.append(f"teams-write:{where['user_id']}:{','.join(teams)}")
        return next(row for row in self.rows if row.user_id == where["user_id"])

    async def delete_many(self, *, where: dict[str, JsonValue]) -> int:
        if "user_delete" in self.failures:
            raise RuntimeError(MISSING_ROW)
        ids = IN_FILTER.validate_python(where)["user_id"]["in"]
        self.effects.append(f"users-delete:{','.join(ids)}")
        return 0


class FakeTeamTable:
    def __init__(self, rows: list[TeamRow], effects: list[str]) -> None:
        self.rows = rows
        self.effects = effects

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[TeamRow]:
        ids = IN_FILTER.validate_python(where)["team_id"]["in"]
        self.effects.append(f"teams-read:{','.join(ids)}")
        wanted = set(ids)
        return [row for row in self.rows if row.team_id in wanted]

    async def update(
        self, *, where: dict[str, JsonValue], data: dict[str, JsonValue]
    ) -> TeamRow:
        del data
        self.effects.append(f"roster-write:{where['team_id']}")
        return next(row for row in self.rows if row.team_id == where["team_id"])


class FakeMembershipTable:
    def __init__(self, rows: list[LiteLLM_TeamMembership], effects: list[str]) -> None:
        self.rows = rows
        self.effects = effects

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[LiteLLM_TeamMembership]:
        ids = IN_FILTER.validate_python(where)["user_id"]["in"]
        self.effects.append(f"team-memberships-read:{','.join(ids)}")
        wanted = set(ids)
        return [row for row in self.rows if row.user_id in wanted]

    async def delete_many(self, *, where: dict[str, JsonValue]) -> int:
        if "team_id" in where:
            team = TEAM_USER_FILTER.validate_python(where)
            ids = team["user_id"]["in"]
            self.effects.append(f"membership-delete:{team['team_id']}:{','.join(ids)}")
            return 0
        ids = IN_FILTER.validate_python(where)["user_id"]["in"]
        self.effects.append(f"team-memberships-delete:{','.join(ids)}")
        return 0


class FakeOrgMembershipTable:
    def __init__(self, rows: list[GrantRow], effects: list[str]) -> None:
        self.rows = rows
        self.effects = effects

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[GrantRow]:
        if "user_role" in where:
            admin = ORG_ADMIN_FILTER.validate_python(where)
            self.effects.append(f"org-admin-read:{admin['user_id']}")
            return [
                row
                for row in self.rows
                if row.user_id == admin["user_id"] and row.user_role == admin["user_role"]
            ]
        ids = IN_FILTER.validate_python(where)["user_id"]["in"]
        self.effects.append(f"target-orgs-read:{','.join(ids)}")
        wanted = set(ids)
        return [row for row in self.rows if row.user_id in wanted]

    async def delete_many(self, *, where: dict[str, JsonValue]) -> int:
        ids = IN_FILTER.validate_python(where)["user_id"]["in"]
        self.effects.append(f"org-memberships-delete:{','.join(ids)}")
        return 0


class FakeTokenTable:
    def __init__(
        self,
        team_rows: list[LiteLLM_VerificationToken],
        user_rows: list[LiteLLM_VerificationToken],
        effects: list[str],
    ) -> None:
        self.team_rows = team_rows
        self.user_rows = user_rows
        self.effects = effects

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[LiteLLM_VerificationToken]:
        if "team_id" in where:
            team = TEAM_USER_FILTER.validate_python(where)
            wanted = set(team["user_id"]["in"])
            return [
                row
                for row in self.team_rows
                if row.team_id == team["team_id"] and row.user_id in wanted
            ]
        wanted = set(IN_FILTER.validate_python(where)["user_id"]["in"])
        return [row for row in self.user_rows if row.user_id in wanted]

    async def delete_many(self, *, where: dict[str, JsonValue]) -> int:
        if "team_id" in where:
            team = TEAM_USER_FILTER.validate_python(where)
            ids = team["user_id"]["in"]
            self.effects.append(f"token-delete:{team['team_id']}:{','.join(ids)}")
            return 0
        ids = IN_FILTER.validate_python(where)["user_id"]["in"]
        self.effects.append(f"tokens-delete:{','.join(ids)}")
        return 0


class FakeInvitationTable:
    def __init__(self, effects: list[str]) -> None:
        self.effects = effects

    async def delete_many(self, *, where: dict[str, JsonValue]) -> int:
        wanted: set[str] = set()
        for clause in USER_OR_FILTER.validate_python(where)["OR"]:
            for values in clause.values():
                wanted.update(values["in"])
        self.effects.append(f"invitations-delete:{','.join(sorted(wanted))}")
        return 0


class FakeMappingTable:
    def __init__(self, rows: list[JwtSeed], effects: list[str]) -> None:
        self.rows = [MappingRow(row) for row in rows]
        self.effects = effects

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[MappingRow]:
        tokens = IN_FILTER.validate_python(where)["token"]["in"]
        self.effects.append(f"jwt:{','.join(tokens)}")
        wanted = set(tokens)
        return [row for row in self.rows if row.token in wanted]


class FakeArchiveTable:
    def __init__(self, effects: list[str], failures: Collection[str]) -> None:
        self.effects = effects
        self.failures = failures

    async def create_many(self, *, data: Sequence[Mapping[str, JsonValue]]) -> None:
        if "archive" in self.failures:
            raise RuntimeError(MISSING_ROW)
        tokens = [str(record["token"]) for record in data]
        changed_by = next(
            (str(r["litellm_changed_by"]) for r in data if r["litellm_changed_by"] is not None), ""
        )
        self.effects.append(f"archive:{','.join(tokens)}:{changed_by}")


class FakeDatabase(PrismaWrapper):
    def __init__(self, seed: Seed, effects: list[str], failures: Collection[str]) -> None:
        self.effects = effects
        self.gone = set(seed["gone_rosters"])
        self.teams = {row["team_id"]: TeamRow(row) for row in seed["teams"]}
        self.litellm_usertable = FakeUserTable(seed["users"], effects, failures)
        self.litellm_teamtable = FakeTeamTable(list(self.teams.values()), effects)
        self.litellm_teammembership = FakeMembershipTable(seed["team_memberships"], effects)
        self.litellm_verificationtoken = FakeTokenTable(
            seed["team_tokens"], seed["user_tokens"], effects
        )
        self.litellm_invitationlink = FakeInvitationTable(effects)
        self.litellm_organizationmembership = FakeOrgMembershipTable(
            [GrantRow(row) for row in seed["org_memberships"]], effects
        )
        self.litellm_jwtkeymapping = FakeMappingTable(seed["jwt_mappings"], effects)
        self.litellm_deletedverificationtoken = FakeArchiveTable(effects, failures)

    def tx(self, *, timeout: timedelta) -> "FakeDatabase":
        del timeout
        return self

    async def __aenter__(self) -> Self:
        self.effects.append("begin")
        return self

    async def __aexit__(
        self,
        _exc_type: type[BaseException] | None,
        _exc: BaseException | None,
        _traceback: TracebackType | None,
    ) -> bool:
        self.effects.append("rollback" if _exc_type is not None else "commit")
        return False

    async def query_raw(self, query: str, *args: str) -> list[dict[str, str]]:
        team_id = args[0]
        if "pg_advisory" in query:
            self.effects.append(f"lock:{team_id}")
            return []
        self.effects.append(f"roster:{team_id}")
        if team_id in self.gone:
            return []
        roster = [
            {"user_id": member.user_id, "user_email": member.user_email, "role": member.role}
            for member in self.teams[team_id].members
        ]
        return [{"members_with_roles": json.dumps(roster)}]


class FakePrismaClient(PrismaClient):
    def __init__(self, database: FakeDatabase) -> None:
        self.db = database


def build(seed: dict[str, JsonValue], effects: list[str], failing: Collection[str]) -> PrismaClient:
    database = FakeDatabase(SEED.validate_python(seed), effects, failing)
    return FakePrismaClient(database)
