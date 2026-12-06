from collections.abc import Mapping
from typing import Literal, TypedDict
from unittest import mock

from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.proxy import proxy_server
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints import organization_endpoints
from pydantic import BaseModel, Field, JsonValue, TypeAdapter


class MembershipSeed(TypedDict):
    organization_id: str
    user_role: str | None


class CallerUserSeed(TypedDict, total=False):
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


WHERE: TypeAdapter[OrganizationWhere] = TypeAdapter(OrganizationWhere)
ROW_KEYS: TypeAdapter[RowKeys] = TypeAdapter(RowKeys)
OBJECT: TypeAdapter[dict[str, JsonValue]] = TypeAdapter(dict[str, JsonValue])
JSON: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)


class FakeRow:
    def __init__(self, value: dict[str, JsonValue]) -> None:
        self.value = value

    def model_dump(self) -> dict[str, JsonValue]:
        return self.value


class FakeMembership:
    def __init__(self, organization_id: str, user_role: str | None = None) -> None:
        self.organization_id = organization_id
        self.user_role = user_role


class FakeMembershipTable:
    def __init__(self, organization_ids: list[str]) -> None:
        self.organization_ids = organization_ids

    async def find_many(
        self,
        *,
        where: Mapping[str, object] | None = None,
        include: Mapping[str, object] | None = None,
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
        where: Mapping[str, object] | None = None,
        include: Mapping[str, object] | None = None,
    ) -> list[JsonValue]:
        del include
        return [row for row in self.rows if _matches(where, row)]

    async def find_unique(
        self,
        *,
        where: Mapping[str, object] | None = None,
        include: Mapping[str, object] | None = None,
    ) -> FakeRow | None:
        del include
        candidate = self.organization
        if candidate is None or not _matches(where, candidate):
            return None
        return FakeRow(OBJECT.validate_python(candidate))


def _matches(where: Mapping[str, object] | None, row: JsonValue) -> bool:
    filters = WHERE.validate_python({} if where is None else dict(where))
    keys = ROW_KEYS.validate_python(row)
    identifier = filters.organization_id
    if isinstance(identifier, InFilter):
        if keys.organization_id not in identifier.in_:
            return False
    elif identifier is not None and keys.organization_id != identifier:
        return False
    alias = filters.organization_alias
    if alias is not None:
        actual = keys.organization_alias
        if actual is None or alias.contains.casefold() not in actual.casefold():
            return False
    return True


class FakeDb:
    def __init__(
        self,
        rows: list[JsonValue],
        organization: JsonValue | None,
        memberships: list[str],
    ) -> None:
        self.litellm_organizationtable = FakeOrganizationTable(rows, organization)
        self.litellm_organizationmembership = FakeMembershipTable(memberships)


class FakePrisma:
    def __init__(self, scenario: Scenario) -> None:
        self.db = FakeDb(
            scenario["organizations"],
            scenario["organization"],
            scenario["memberships"],
        )


class FakeUser:
    def __init__(self, memberships: list[FakeMembership]) -> None:
        self.organization_memberships = memberships


class FakeUserLookup:
    def __init__(self, user: FakeUser | None) -> None:
        self.user = user

    async def __call__(self, **kwargs: object) -> FakeUser | None:
        del kwargs
        return self.user


class Auth:
    def __init__(self, caller: UserAPIKeyAuth) -> None:
        self.caller = caller

    def __call__(self) -> UserAPIKeyAuth:
        return self.caller


def _caller(scenario: Scenario) -> UserAPIKeyAuth:
    return UserAPIKeyAuth(
        user_id=scenario["user_id"],
        user_role=LitellmUserRoles(scenario["role"]),
    )


def _user(seed: CallerUserSeed | None) -> FakeUser | None:
    if seed is None:
        return None
    memberships = seed.get("organization_memberships") or []
    return FakeUser(
        [
            FakeMembership(membership["organization_id"], membership["user_role"])
            for membership in memberships
        ]
    )


def _client(scenario: Scenario) -> TestClient:
    app = FastAPI()
    app.include_router(organization_endpoints.router)
    app.dependency_overrides[organization_endpoints.user_api_key_auth] = Auth(_caller(scenario))
    return TestClient(app)


def _path(path: str, query: str | None) -> str:
    return path if query is None else f"{path}?{query}"


def _request(client: TestClient, scenario: Scenario) -> Answer:
    route = scenario["route"]
    if route == "list":
        response = client.get(_path("/organization/list", scenario["query"]))
    elif route == "info_get":
        response = client.get(_path("/organization/info", scenario["query"]))
    else:
        response = client.post(
            "/organization/info",
            content=JSON.dump_json(scenario["body"]),
            headers={"content-type": "application/json"},
        )
    return Answer(status=response.status_code, body=JSON.validate_json(response.content))


def _answer(scenario: Scenario) -> Answer:
    database = FakePrisma(scenario) if scenario["database"] else None
    lookup = FakeUserLookup(_user(scenario["caller_user"]))
    with (
        mock.patch.object(proxy_server, "prisma_client", new=database),
        mock.patch.object(proxy_server, "premium_user", new=True),
        mock.patch.object(organization_endpoints, "get_user_object", new=lookup),
        _client(scenario) as client,
    ):
        return _request(client, scenario)


def run(input_value: Input) -> list[Answer]:
    return [_answer(scenario) for scenario in input_value["scenarios"]]
