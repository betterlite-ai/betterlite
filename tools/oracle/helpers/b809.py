import asyncio
import contextlib
import io
import sys
from collections.abc import Mapping
from types import ModuleType
from typing import Final, Literal, NotRequired, TypedDict

from fastapi import HTTPException
from litellm._service_logger import ServiceLogging
from litellm.caching.caching import DualCache, RedisCache
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.models.budget import LiteLLM_BudgetTable
from litellm.models.team import LiteLLM_TeamTable
from litellm.models.team_membership import LiteLLM_TeamMembership
from litellm.proxy._types import (
    ResetSpendRequest,
    TeamMemberResetBudgetResponse,
    UserAPIKeyAuth,
)
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import team_endpoints
from litellm.proxy.utils import InternalUsageCache, PrismaClient, ProxyLogging
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter, ValidationError
from typing_extensions import override

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
COUNTER_KEY: Final = "spend:team_member:{user_id}:{team_id}"
FLOOR_TTL: Final = 5
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
AUTH: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
BUDGET_RESULT: Final[TypeAdapter[TeamMemberResetBudgetResponse]] = TypeAdapter(
    TeamMemberResetBudgetResponse
)
SPEND: Final[TypeAdapter[float]] = TypeAdapter(float)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)


class CallerSeed(TypedDict):
    user_id: NotRequired[str]
    user_role: NotRequired[str]


class TeamSeed(TypedDict):
    member_budget_id: NotRequired[str]


class MembershipSeed(TypedDict):
    spend: NotRequired[float | None]
    budget_id: NotRequired[str | None]
    max_budget: NotRequired[float | None]


class Call(TypedDict):
    endpoint: Literal["spend", "budget"]
    database: NotRequired[bool]
    allowed: NotRequired[bool]
    caller: CallerSeed
    team_id: str
    user_id: str
    team: TeamSeed
    membership: NotRequired[MembershipSeed | None]
    budgets: NotRequired[list[str]]
    body: NotRequired[JsonValue]


class Answer(TypedDict):
    status: int
    detail: JsonValue
    spend_writes: list[float]
    budget_writes: list[str | None]
    budget_reads: list[str]
    member_reads: list[bool]
    counter: float | None


class BudgetLink(TypedDict):
    connect: NotRequired[dict[str, str]]
    disconnect: NotRequired[bool]


BUDGET_LINK: Final[TypeAdapter[BudgetLink]] = TypeAdapter(BudgetLink)


# the proxy tables the member reset reaches, as the Prisma client would hand them over
class TeamTable:
    def __init__(self, row: LiteLLM_TeamTable) -> None:
        self.row = row

    async def find_unique(
        self, *, where: Mapping[str, JsonValue], include: Mapping[str, JsonValue] | None = None
    ) -> LiteLLM_TeamTable | None:
        del where, include
        return self.row


class MembershipTable:
    def __init__(self, row: LiteLLM_TeamMembership | None) -> None:
        self.row = row
        self.spend_writes: list[float] = []
        self.budget_writes: list[str | None] = []
        self.member_reads: list[bool] = []

    async def find_unique(
        self, *, where: Mapping[str, JsonValue], include: Mapping[str, JsonValue] | None = None
    ) -> LiteLLM_TeamMembership | None:
        del where
        self.member_reads.append(include is not None)
        if self.row is None:
            return None
        if include is None:
            return self.row.model_copy(update={"litellm_budget_table": None})
        return self.row

    async def update(
        self, *, where: Mapping[str, JsonValue], data: Mapping[str, JsonValue]
    ) -> None:
        del where
        spend = data.get("spend")
        if spend is not None:
            self.spend_writes.append(SPEND.validate_python(spend))
            return
        link = BUDGET_LINK.validate_python(data["litellm_budget_table"])
        connect = link.get("connect")
        self.budget_writes.append(None if connect is None else connect["budget_id"])


class BudgetRow(BaseModel):
    budget_id: str


class BudgetTable:
    def __init__(self, budget_ids: frozenset[str]) -> None:
        self.budget_ids = budget_ids
        self.reads: list[str] = []

    async def find_unique(self, *, where: Mapping[str, JsonValue]) -> BudgetRow | None:
        budget_id = TEXT.validate_python(where["budget_id"])
        self.reads.append(budget_id)
        return BudgetRow(budget_id=budget_id) if budget_id in self.budget_ids else None


class Db:
    def __init__(self, team: TeamTable, memberships: MembershipTable, budgets: BudgetTable) -> None:
        self.litellm_teamtable = team
        self.litellm_teammembership = memberships
        self.litellm_budgettable = budgets


class Client(PrismaClient):
    def __init__(self, db: Db) -> None:
        self.db = db

    @property
    @override
    def writer_db(self) -> Db:
        return self.db


class QuietLog(ProxyLogging):
    def __init__(self) -> None: ...

    service_logging_obj: ServiceLogging = ServiceLogging()
    internal_usage_cache: InternalUsageCache = InternalUsageCache(
        dual_cache=DualCache(default_in_memory_ttl=1)
    )


# the spend counter cache the invalidation sets, kept where the answer can read it
class Counters(InMemoryCache):
    def __init__(self) -> None:
        super().__init__()
        self.published: dict[str, JsonValue] = {}

    @override
    def set_cache(self, key: str, value: JsonValue, **_kwargs: JsonValue) -> None:
        self.published[key] = value


class ProxyServer(ModuleType):
    prisma_client: PrismaClient | None
    proxy_logging_obj: ProxyLogging
    user_api_key_cache: UserApiKeyCache
    spend_counter_cache: DualCache
    redis_usage_cache: RedisCache | None
    SPEND_DB_FLOOR_CACHE_TTL_SECONDS: int


def team_row(call: Call) -> LiteLLM_TeamTable:
    metadata: dict[str, JsonValue] = {}
    default_id = call["team"].get("member_budget_id")
    if default_id is not None:
        metadata["team_member_budget_id"] = default_id
    members: list[JsonValue] = []
    caller_id = call["caller"].get("user_id")
    if call.get("allowed") is not False and caller_id is not None:
        members.append({"user_id": caller_id, "role": "admin"})
    row: dict[str, JsonValue] = {
        "team_id": call["team_id"],
        "metadata": metadata,
        "members_with_roles": members,
    }
    return TEAM.validate_python(row)


def membership_row(call: Call) -> LiteLLM_TeamMembership | None:
    seed = call.get("membership")
    if seed is None:
        return None
    budget_id = seed.get("budget_id")
    max_budget = seed.get("max_budget")
    budget = (
        None
        if max_budget is None
        else LiteLLM_BudgetTable(budget_id=budget_id, max_budget=max_budget)
    )
    return LiteLLM_TeamMembership(
        user_id=call["user_id"],
        team_id=call["team_id"],
        budget_id=budget_id,
        spend=seed.get("spend"),
        litellm_budget_table=budget,
    )


def caller_auth(seed: CallerSeed) -> UserAPIKeyAuth:
    fields: dict[str, JsonValue] = {}
    user_id = seed.get("user_id")
    if user_id is not None:
        fields["user_id"] = user_id
    user_role = seed.get("user_role")
    if user_role is not None:
        fields["user_role"] = user_role
    return AUTH.validate_python(fields)


def budget_ids(call: Call) -> frozenset[str]:
    given = call.get("budgets")
    return frozenset() if given is None else frozenset(given)


def proxy_module(
    call: Call, memberships: MembershipTable, budgets: BudgetTable, counters: Counters
) -> UserApiKeyCache:
    cache = UserApiKeyCache(in_memory_cache=InMemoryCache(), default_in_memory_ttl=60.0)
    proxy = ProxyServer(PROXY_MODULE)
    if call.get("database") is False:
        proxy.prisma_client = None
    else:
        proxy.prisma_client = Client(Db(TeamTable(team_row(call)), memberships, budgets))
    proxy.proxy_logging_obj = QuietLog()
    proxy.user_api_key_cache = cache
    proxy.spend_counter_cache = DualCache(in_memory_cache=counters)
    proxy.redis_usage_cache = None
    proxy.SPEND_DB_FLOOR_CACHE_TTL_SECONDS = FLOOR_TTL
    sys.modules[PROXY_MODULE] = proxy
    return cache


def result(  # noqa: E501, PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3880-L4130
    call: Call,
    status: int,
    detail: JsonValue,
    table: MembershipTable,
    budgets: BudgetTable,
    counters: Counters,
) -> Answer:
    key = COUNTER_KEY.format(user_id=call["user_id"], team_id=call["team_id"])
    published = counters.published.get(key)
    return {
        "status": status,
        "detail": detail,
        "spend_writes": list(table.spend_writes),
        "budget_writes": list(table.budget_writes),
        "budget_reads": list(budgets.reads),
        "member_reads": list(table.member_reads),
        "counter": None if published is None else SPEND.validate_python(published),
    }


def empty(status: int, detail: JsonValue) -> Answer:
    return {
        "status": status,
        "detail": detail,
        "spend_writes": [],
        "budget_writes": [],
        "budget_reads": [],
        "member_reads": [],
        "counter": None,
    }


def validation_issues(error: ValidationError) -> list[JsonValue]:
    issues: list[JsonValue] = []
    for issue in error.errors(include_url=False):
        loc: list[JsonValue] = ["body"]
        loc.extend(issue["loc"])
        issue_value: dict[str, JsonValue] = {"type": issue["type"], "loc": loc, "msg": issue["msg"]}
        issues.append(issue_value)
    return issues


async def spend_answer(call: Call) -> Answer:
    try:
        data = ResetSpendRequest.model_validate(call.get("body"))
    except ValidationError as error:
        return empty(422, JSON.validate_python(validation_issues(error)))
    table = MembershipTable(membership_row(call))
    budgets = BudgetTable(budget_ids(call))
    counters = Counters()
    proxy_module(call, table, budgets, counters)
    try:
        response = await team_endpoints.reset_team_member_spend_fn(  # noqa: E501  # type: ignore[misc]  # pyright: ignore[reportAny, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3970-L4033
            team_id=call["team_id"],
            user_id=call["user_id"],
            data=data,
            user_api_key_dict=caller_auth(call["caller"]),
        )
    except HTTPException as error:
        return result(
            call, error.status_code, JSON.validate_python(error.detail), table, budgets, counters
        )
    return result(call, 200, JSON.validate_python(response), table, budgets, counters)  # noqa: E501  # type: ignore[misc]  # pyright: ignore[reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L4032


async def budget_answer(call: Call) -> Answer:
    table = MembershipTable(membership_row(call))
    budgets = BudgetTable(budget_ids(call))
    counters = Counters()
    proxy_module(call, table, budgets, counters)
    try:
        response = await team_endpoints.reset_team_member_budget_fn(  # noqa: E501  # type: ignore[misc]  # pyright: ignore[reportAny, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L4069-L4123
            team_id=call["team_id"],
            user_id=call["user_id"],
            user_api_key_dict=caller_auth(call["caller"]),
        )
    except HTTPException as error:
        return result(
            call, error.status_code, JSON.validate_python(error.detail), table, budgets, counters
        )
    validated = BUDGET_RESULT.validate_python(response)  # noqa: E501  # type: ignore[misc]  # pyright: ignore[reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4871-L4876
    return result(
        call, 200, JSON.validate_json(validated.model_dump_json()), table, budgets, counters
    )


async def answer(call: Call) -> Answer:
    match call["endpoint"]:
        case "spend":
            return await spend_answer(call)
        case "budget":
            return await budget_answer(call)


def run(input_value: Call) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        answer_value = asyncio.run(answer(input_value))
    return JSON.validate_python(answer_value)
