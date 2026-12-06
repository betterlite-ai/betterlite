import asyncio
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import Final, Literal, TypeAlias, TypedDict, cast

from litellm.proxy import proxy_server
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints import internal_user_endpoints
from litellm.proxy.management_endpoints.common_daily_activity import (
    CanonicalDateRange,
    DailySpendRecord,
    InvalidDateRange,
    parse_canonical_date_range,
    raise_public,
)
from litellm.proxy.management_endpoints.internal_user_endpoints import (
    _resolve_user_email_metadata,  # pyright: ignore[reportPrivateUsage, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L2878-L2889
    get_user_daily_activity,
)
from litellm.proxy.utils import PrismaClient
from litellm.types.proxy.management_endpoints.common_daily_activity import (
    SpendAnalyticsPaginatedResponse as AnalyticsPage,
)
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException

JSON: Final = TypeAdapter(JsonValue)
NO_DB: Final = "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"

Role: TypeAlias = Literal[
    "proxy_admin",
    "proxy_admin_viewer",
    "org_admin",
    "internal_user",
    "internal_user_viewer",
    "team",
    "customer",
]


MetadataMap: TypeAlias = dict[str, dict[str, JsonValue]]
ResolveMetadata: TypeAlias = Callable[[Sequence[DailySpendRecord]], Awaitable[MetadataMap]]
MetadataResolver: TypeAlias = Callable[
    [PrismaClient, Sequence[DailySpendRecord]], Awaitable[MetadataMap]
]
# LiteLLM's get_user_daily_activity parameter list, in order
ActivityEndpoint: TypeAlias = Callable[
    [
        str | None,
        str | None,
        str | None,
        str | None,
        str | None,
        int,
        int,
        int | None,
        bool,
        UserAPIKeyAuth,
    ],
    Awaitable[AnalyticsPage],
]

RESOLVE_METADATA: Final[MetadataResolver] = cast(MetadataResolver, _resolve_user_email_metadata)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L2878-L2889
ACTIVITY_ENDPOINT: Final[ActivityEndpoint] = cast(ActivityEndpoint, get_user_daily_activity)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L2892-L3004


class Caller(TypedDict):
    user_id: str | None
    user_role: Role | None


class UserRow(TypedDict):
    user_id: str
    user_email: str | None
    user_alias: str | None


class MetadataCall(TypedDict):
    function: Literal["metadata"]
    records: list[str | None]
    users: list[UserRow]


class EndpointCall(TypedDict):
    function: Literal["endpoint"]
    caller: Caller
    user_id: str | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    page: int
    page_size: int
    timezone: int | None
    include_current_utc_day: bool
    database: bool
    failure: str | None
    records: list[str | None]


Call: TypeAlias = MetadataCall | EndpointCall


class Input(TypedDict):
    calls: list[Call]


class ForwardedCall(TypedDict):
    prisma_client: PrismaClient | None
    table_name: str
    entity_id_field: str
    entity_id: str | None
    entity_metadata_field: Mapping[str, dict[str, JsonValue]] | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    page: int
    page_size: int
    timezone_offset_minutes: int | None
    include_current_utc_day: bool
    resolve_entity_metadata: ResolveMetadata | None


class Forwarded(TypedDict):
    entity_ids: list[str] | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    page: int
    page_size: int
    timezone_offset_minutes: int | None
    include_current_utc_day: bool


class UserFilter(TypedDict):
    user_id: Mapping[str, Sequence[str]]


@dataclass(frozen=True)
class Record:
    user_id: str | None


@dataclass(frozen=True)
class UserRecord:
    user_id: str
    user_email: str | None
    user_alias: str | None


class RowsTable:
    def __init__(self, records: Sequence[UserRecord]) -> None:
        self.records = tuple(records)

    async def find_many(
        self, *, where: Mapping[str, JsonValue] | None = None
    ) -> Sequence[UserRecord]:
        await asyncio.sleep(0)
        if where is None:
            raise TypeError("the fake user table needs a user_id filter")
        filters = cast("UserFilter", where)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L2888
        ids = filters["user_id"]["in"]
        return [record for record in self.records if record.user_id in ids]


class BrokenTable:
    async def find_many(
        self, *, where: Mapping[str, JsonValue] | None = None
    ) -> Sequence[UserRecord]:
        await asyncio.sleep(0)
        if where is not None:
            raise RuntimeError(NO_DB)
        raise TypeError("the fake user table needs a user_id filter")


class FakeWrapper(PrismaWrapper):
    def __init__(self, user_table: RowsTable | BrokenTable) -> None:
        self.litellm_usertable = user_table


class FakePrismaClient(PrismaClient):
    def __init__(self, wrapper: FakeWrapper) -> None:
        self.db = wrapper


class ScriptedPage:
    def __init__(self, *, records: Sequence[str | None], failure: str | None) -> None:
        self.records = records
        self.failure = failure
        self.result: JsonValue | None = None

    async def __call__(self, **kwargs: JsonValue) -> AnalyticsPage:
        call = cast("ForwardedCall", kwargs)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_daily_activity.py#L886-L976
        date_range = parse_canonical_date_range(call["start_date"], call["end_date"])
        match date_range:
            case InvalidDateRange():
                raise_public(date_range)
            case CanonicalDateRange():
                pass
        if self.failure is not None:
            raise RuntimeError(self.failure)
        metadata: MetadataMap = {}
        resolve = call["resolve_entity_metadata"]
        if resolve is not None:
            records = tuple(Record(user_id) for user_id in self.records)
            metadata = await resolve(
                cast("Sequence[DailySpendRecord]", records)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_daily_activity.py#L96-L143
            )
        self.result = JSON.validate_python(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_daily_activity.py#L886-L976
            {"endpoint": endpoint_payload(call), "metadata": metadata}
        )
        return AnalyticsPage(results=[])


def endpoint_payload(call: ForwardedCall) -> Forwarded:
    entity_id = call["entity_id"]
    return {
        "entity_ids": None if entity_id is None else [entity_id],
        "start_date": call["start_date"],
        "end_date": call["end_date"],
        "model": call["model"],
        "api_key": call["api_key"],
        "page": call["page"],
        "page_size": call["page_size"],
        "timezone_offset_minutes": call["timezone_offset_minutes"],
        "include_current_utc_day": call["include_current_utc_day"],
    }


def caller_key(caller: Caller) -> UserAPIKeyAuth:
    role = caller["user_role"]
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=None if role is None else LitellmUserRoles(role),
    )


async def metadata_answer(call: MetadataCall) -> JsonValue:
    records = tuple(Record(user_id) for user_id in call["records"])
    users = tuple(
        UserRecord(row["user_id"], row["user_email"], row["user_alias"])
        for row in call["users"]
    )
    client = FakePrismaClient(FakeWrapper(RowsTable(users)))
    metadata = await RESOLVE_METADATA(
        client,
        cast("Sequence[DailySpendRecord]", records)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_daily_activity.py#L96-L143
    )
    return {"metadata": JSON.validate_python(metadata)}


async def endpoint_answer(call: EndpointCall) -> JsonValue:
    page = ScriptedPage(records=call["records"], failure=call["failure"])
    auth = caller_key(call["caller"])
    client: PrismaClient | None = None
    if call["database"]:
        client = FakePrismaClient(FakeWrapper(BrokenTable()))
    internal_user_endpoints.get_daily_activity = page  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateImportUsage, reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_daily_activity.py#L886-L976
    proxy_server.prisma_client = client
    try:
        _ = await ACTIVITY_ENDPOINT(
            call["start_date"],
            call["end_date"],
            call["model"],
            call["api_key"],
            call["user_id"],
            call["page"],
            call["page_size"],
            call["timezone"],
            call["include_current_utc_day"],
            auth,
        )
    except HTTPException as error:
        return {
            "raised": {
                "status_code": error.status_code,
                "detail": JSON.validate_python(error.detail),
            }
        }
    result = page.result
    if result is None:
        raise RuntimeError("the scripted page never ran")
    return result


def run(input_value: Input) -> JsonValue:
    answers: list[JsonValue] = []
    for call in input_value["calls"]:
        if call["function"] == "metadata":
            answers.append(asyncio.run(metadata_answer(call)))
        else:
            answers.append(asyncio.run(endpoint_answer(call)))
    return JSON.validate_python(answers)
