import asyncio
from collections.abc import Awaitable, Callable, Mapping
from datetime import UTC, datetime
from typing import Final, Literal, TypeAlias, TypedDict, cast

from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.models.organization_membership import LiteLLM_OrganizationMembershipTable
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy import proxy_server
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import organization_endpoints
from litellm.proxy.utils import PrismaClient
from pydantic import BaseModel, Field, JsonValue, TypeAdapter

MEMBERSHIP_STAMP: Final = datetime(2026, 1, 1, tzinfo=UTC)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]


class MembershipSeed(TypedDict):
    organization_id: str
    user_role: str | None


class CallerUserSeed(TypedDict, total=False):
    user_id: str
    organization_memberships: list[MembershipSeed] | None


class Scenario(TypedDict):
    route: Literal["list", "info_get", "info_post"]
    database: bool
    role: str
    user_id: str | None
    query: str | None
    body: JsonValue
    memberships: list[str]
    organizations: list[JsonValue]
    organization: JsonValue | None
    caller_user: CallerUserSeed | None


class Input(TypedDict):
    scenarios: list[Scenario]


class Answer(TypedDict):
    status: int
    body: JsonValue


class InFilter(BaseModel):
    in_: list[str] = Field(alias="in")


class ContainsFilter(BaseModel):
    contains: str


class OrganizationWhere(BaseModel):
    organization_id: str | InFilter | None = None
    organization_alias: ContainsFilter | None = None


class RowKeys(BaseModel):
    organization_id: str | None = None
    organization_alias: str | None = None


WHERE: Final[TypeAdapter[OrganizationWhere]] = TypeAdapter(OrganizationWhere)
ROW_KEYS: Final[TypeAdapter[RowKeys]] = TypeAdapter(RowKeys)
OBJECT: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class FakeRow(dict[str, JsonValue]):
    def model_dump(self) -> dict[str, JsonValue]:
        return dict(self)


class FakeMembership:
    def __init__(self, organization_id: str) -> None:
        self.organization_id = organization_id


class FakeMembershipTable:
    def __init__(self, organization_ids: list[str]) -> None:
        self.organization_ids = organization_ids

    async def find_many(
        self,
        *,
        where: Mapping[str, JsonValue] | None = None,
        include: Mapping[str, JsonValue] | None = None,
    ) -> list[FakeMembership]:
        del where, include
        return [FakeMembership(identifier) for identifier in self.organization_ids]


class FakeOrganizationTable:
    def __init__(self, rows: list[JsonValue], organization: JsonValue | None) -> None:
        self.rows = rows
        self.organization = organization

    async def find_many(
        self,
        *,
        where: Mapping[str, JsonValue] | None = None,
        include: Mapping[str, JsonValue] | None = None,
    ) -> list[JsonValue]:
        del include
        return [row for row in self.rows if _matches(where, row)]

    async def find_unique(
        self,
        *,
        where: Mapping[str, JsonValue] | None = None,
        include: Mapping[str, JsonValue] | None = None,
    ) -> FakeRow | None:
        del include
        candidate = self.organization
        if candidate is None or not _matches(where, candidate):
            return None
        return FakeRow(OBJECT.validate_python(candidate))


def _matches(where: Mapping[str, JsonValue] | None, row: JsonValue) -> bool:
    raw: Mapping[str, JsonValue] = {} if where is None else where
    filters = WHERE.validate_python(raw)
    keys = ROW_KEYS.validate_python(row)
    identifier = filters.organization_id
    matched = True
    if identifier is not None:
        match identifier:
            case InFilter():
                matched = keys.organization_id in identifier.in_
            case str():
                matched = keys.organization_id == identifier
    if not matched:
        return False
    alias = filters.organization_alias
    if alias is not None:
        actual = keys.organization_alias
        if actual is None or alias.contains.casefold() not in actual.casefold():
            return False
    return True


class FakeDb:
    def __init__(self, scenario: Scenario) -> None:
        self.litellm_organizationtable = FakeOrganizationTable(
            scenario["organizations"], scenario["organization"]
        )
        self.litellm_organizationmembership = FakeMembershipTable(scenario["memberships"])


class FakePrisma:
    def __init__(self, scenario: Scenario) -> None:
        self.db = FakeDb(scenario)


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = {
            cast(AuthCheck, user_api_key_auth): self.auth  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3432-L3441
        }
        self.include_router(organization_endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def _user(seed: CallerUserSeed, user_id: str) -> LiteLLM_UserTable:
    seeded = seed.get("organization_memberships")
    rows = [] if seeded is None else seeded
    memberships = [
        LiteLLM_OrganizationMembershipTable(
            user_id=user_id,
            organization_id=membership["organization_id"],
            user_role=membership["user_role"],
            created_at=MEMBERSHIP_STAMP,
            updated_at=MEMBERSHIP_STAMP,
        )
        for membership in rows
    ]
    return LiteLLM_UserTable(user_id=user_id, organization_memberships=memberships)


def _request(client: TestClient, scenario: Scenario) -> Answer:
    route = scenario["route"]
    if route == "info_post":
        response = client.post(
            "/organization/info",
            content=JSON.dump_json(scenario["body"]),
            headers={"content-type": "application/json"},
        )
    else:
        path = "/organization/list" if route == "list" else "/organization/info"
        target = path if scenario["query"] is None else f"{path}?{scenario['query']}"
        response = client.get(target)
    return Answer(status=response.status_code, body=JSON.validate_json(response.content))


async def _answer(scenario: Scenario) -> Answer:
    database = FakePrisma(scenario) if scenario["database"] else None
    proxy_server.prisma_client = cast(PrismaClient | None, database)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2609
    proxy_server.premium_user = True
    user_id = scenario["user_id"]
    seed = scenario["caller_user"]
    if user_id is not None and seed is not None:
        cache = UserApiKeyCache()
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=user_id,
            value=_user(seed, user_id),
            model_type=LiteLLM_UserTable,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/user.py#L19
        )
        proxy_server.user_api_key_cache = cache
    caller = UserAPIKeyAuth(user_id=user_id, user_role=LitellmUserRoles(scenario["role"]))
    client = TestClient(App(caller), raise_server_exceptions=False)
    return _request(client, scenario)


async def _answers(input_value: Input) -> list[Answer]:
    return [
        await _answer(scenario) for scenario in input_value["scenarios"]
    ]


def run(input_value: Input) -> list[Answer]:
    return asyncio.run(
        _answers(input_value)
    )
