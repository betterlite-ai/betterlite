import asyncio
from collections.abc import Awaitable, Callable
from logging import getLogger
from typing import Final, Literal, TypedDict

from litellm.models.user import LiteLLM_UserTable
from litellm.proxy._types import LitellmUserRoles, SSOUserDefinedValues
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints.types import CustomOpenID
from litellm.proxy.management_endpoints.ui_sso import (
    SSOAuthenticationHandler,
    apply_user_info_values_to_sso_user_defined_values,
)
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter

UPSERT: Final[
    Callable[
        [
            CustomOpenID | dict[str, JsonValue] | None,
            LiteLLM_UserTable,
            str | None,
            SSOUserDefinedValues | None,
            PrismaClient,
        ],
        Awaitable[LiteLLM_UserTable | None],
    ]
] = SSOAuthenticationHandler.upsert_sso_user


class IdentityInput(TypedDict):
    kind: Literal["custom", "plain"]
    id: str | None
    email: str | None
    first_name: str | None
    last_name: str | None
    display_name: str | None
    provider: str | None
    team_ids: list[str]
    user_role: str | None


class Input(TypedDict):
    identity: IdentityInput | None
    user_email: str | None
    user_info: dict[str, JsonValue] | None
    user_defined_values: SSOUserDefinedValues | None


class TableUpdate(TypedDict):
    where: dict[str, str]
    data: dict[str, JsonValue]


JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)
INPUT: Final[TypeAdapter[Input]] = TypeAdapter(Input)


class FakeUserTable:
    updates: list[TableUpdate]

    def __init__(self) -> None:
        self.updates = []

    async def update_many(
        self, *, where: dict[str, str], data: dict[str, JsonValue]
    ) -> int:
        self.updates.append({"where": where, "data": data})
        return 0


class FakeDatabase(PrismaWrapper):
    def __init__(self, users: FakeUserTable) -> None:
        self.litellm_usertable = users


class FakePrismaClient(PrismaClient):
    def __init__(self, database: FakeDatabase) -> None:
        self.db = database


def sso_result(identity: IdentityInput) -> CustomOpenID | dict[str, JsonValue]:
    if identity["kind"] == "custom":
        role = identity["user_role"]
        return CustomOpenID(
            id=identity["id"],
            email=identity["email"],
            first_name=identity["first_name"],
            last_name=identity["last_name"],
            display_name=identity["display_name"],
            provider=identity["provider"],
            team_ids=identity["team_ids"],
            user_role=None if role is None else LitellmUserRoles(role),
        )
    plain: dict[str, JsonValue] = {
        "id": identity["id"],
        "display_name": identity["display_name"],
        "first_name": identity["first_name"],
        "last_name": identity["last_name"],
    }
    return plain


async def upsert_result(
    result: CustomOpenID | dict[str, JsonValue] | None,
    info: LiteLLM_UserTable,
    email: str | None,
    client: PrismaClient,
) -> None:
    await UPSERT(result, info, email, None, client)


def run(input_value: JsonValue) -> JsonValue:
    record = INPUT.validate_python(input_value)
    identity = record["identity"]
    result = None if identity is None else sso_result(identity)
    info = None if record["user_info"] is None else USER.validate_python(record["user_info"])
    table = FakeUserTable()
    logger = getLogger("LiteLLM Proxy")
    previous_handlers = list(logger.handlers)
    previous_propagate = logger.propagate
    logger.handlers = []
    logger.propagate = False
    try:
        if info is not None:
            client = FakePrismaClient(FakeDatabase(table))
            asyncio.run(upsert_result(result, info, record["user_email"], client))
        values = apply_user_info_values_to_sso_user_defined_values(
            info, record["user_defined_values"]
        )
    finally:
        logger.handlers = previous_handlers
        logger.propagate = previous_propagate
    updates = table.updates
    update_data: JsonValue
    if info is None:
        update_data = None
    elif len(updates) == 1:
        update_data = JSON.validate_python(updates[0]["data"])
    else:
        raise RuntimeError("upsert_sso_user did not write exactly one update")
    answer: dict[str, JsonValue] = {
        "update_data": update_data,
        "user_defined_values": JSON.validate_python(values),
    }
    return JSON.validate_python(answer)
