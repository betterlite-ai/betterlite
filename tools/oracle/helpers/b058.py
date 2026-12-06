import asyncio
from typing import TypedDict

from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints.organization_endpoints import (
    resolve_organization_daily_activity_scope,
)
from litellm.proxy.utils import PrismaClient
from pydantic import BaseModel, Field, JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

JSON: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)


class MembershipInput(TypedDict):
    organization_id: str
    user_role: str | None


class OrganizationInput(TypedDict):
    organization_id: str
    organization_alias: str | None


class Step(TypedDict):
    organization_ids: list[str] | None


class Call(TypedDict):
    admin_view: bool
    user_id: str | None
    memberships: list[MembershipInput]
    organizations: list[OrganizationInput]
    steps: list[Step]


class Membership(BaseModel):
    organization_id: str
    user_role: str | None


class Organization(BaseModel):
    organization_id: str
    organization_alias: str | None


class InFilter(BaseModel):
    ids: list[str] = Field(alias="in")


class RejectionDetail(BaseModel):
    error: str


class Rejection(BaseModel):
    status_code: int
    detail: RejectionDetail


class Board:
    def __init__(self) -> None:
        self.events: list[str] = []


class MembershipTable:
    def __init__(self, board: Board, rows: list[Membership]) -> None:
        self.board = board
        self.rows = rows

    async def find_many(self, where: dict[str, str | None]) -> list[Membership]:
        user_id = where.get("user_id")
        self.board.events.append(f"memberships {user_id}")
        return list(self.rows)


class OrganizationTable:
    def __init__(self, board: Board, rows: list[Organization]) -> None:
        self.board = board
        self.rows = rows

    async def find_many(self, where: dict[str, InFilter]) -> list[Organization]:
        raw_filter = where.get("organization_id")
        if raw_filter is None:
            self.board.events.append("organizations all")
            return list(self.rows)
        filter_value = TypeAdapter(InFilter).validate_python(raw_filter)
        self.board.events.append(f"organizations in {','.join(filter_value.ids)}")
        wanted = set(filter_value.ids)
        return [row for row in self.rows if row.organization_id in wanted]


class FakeDb(PrismaWrapper):
    def __init__(self, board: Board, call: Call) -> None:
        self.tables: dict[str, MembershipTable | OrganizationTable] = {
            "litellm_organizationmembership": MembershipTable(
                board, [Membership(**row) for row in call["memberships"]]
            ),
            "litellm_organizationtable": OrganizationTable(
                board, [Organization(**row) for row in call["organizations"]]
            ),
        }

    @override
    def __getattr__(self, name: str) -> MembershipTable | OrganizationTable:
        table = self.tables.get(name)
        if table is None:
            raise AttributeError(name)
        return table


class FakePrismaClient(PrismaClient):
    def __init__(self, board: Board, call: Call) -> None:
        self.db = FakeDb(board, call)


async def resolved_step(
    call: Call, step: Step, client: FakePrismaClient, board: Board
) -> JsonValue:
    caller = UserAPIKeyAuth(
        user_id=call["user_id"],
        user_role=LitellmUserRoles.PROXY_ADMIN if call["admin_view"] else None,
    )
    requested = step["organization_ids"]
    try:
        scope = await resolve_organization_daily_activity_scope(
            organization_ids=None if requested is None else tuple(requested),
            prisma_client=client,
            user_api_key_dict=caller,
        )
    except HTTPException as raised:
        rejection = TypeAdapter(Rejection).validate_python(raised, from_attributes=True)
        rejection_events: list[JsonValue] = list[JsonValue](board.events)
        error: JsonValue = {
            "status": rejection.status_code,
            "detail": rejection.detail.error,
        }
        empty_metadata: dict[str, JsonValue] = {}
        rejection_payload: dict[str, JsonValue] = {
            "organization_ids": None,
            "metadata": empty_metadata,
            "error": error,
            "events": rejection_events,
        }
        return JSON.validate_python(rejection_payload)
    events: list[JsonValue] = list[JsonValue](board.events)
    organization_ids: list[JsonValue] | None = None
    if scope.organization_ids is not None:
        organization_ids = list[JsonValue](scope.organization_ids)
    # LiteLLM stores the metadata in a MappingProxyType, which pydantic's JsonValue refuses.
    metadata: JsonValue = JSON.validate_python(
        {
            organization_id: dict(alias)
            for organization_id, alias in scope.organization_metadata.items()
        }
    )
    payload: dict[str, JsonValue] = {
        "organization_ids": organization_ids,
        "metadata": metadata,
        "error": None,
        "events": events,
    }
    return JSON.validate_python(payload)


async def step_outputs(
    call: Call, client: FakePrismaClient, board: Board
) -> list[JsonValue]:
    outputs: list[JsonValue] = []
    for step in call["steps"]:
        board.events.clear()
        outputs.append(await resolved_step(call, step, client, board))
    return outputs


def run(input_value: Call) -> JsonValue:
    board = Board()
    client = FakePrismaClient(board, input_value)
    steps = asyncio.run(step_outputs(input_value, client, board))
    payload: dict[str, JsonValue] = {"steps": steps}
    return JSON.validate_python(payload)
