import sys
from collections.abc import Mapping
from types import ModuleType

from litellm._service_logger import ServiceLogging
from litellm.caching.dual_cache import DualCache
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.caching.redis_cache import RedisCache
from litellm.models.budget import LiteLLM_BudgetTable
from litellm.models.team import LiteLLM_TeamTable
from litellm.models.team_membership import LiteLLM_TeamMembership
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.utils import InternalUsageCache, PrismaClient, ProxyLogging
from pydantic import BaseModel, JsonValue
from typing_extensions import override

from .types import (
    AUTH,
    BUDGET_LINK,
    FLOOR_TTL,
    PROXY_MODULE,
    SPEND,
    TEAM,
    TEXT,
    Call,
    CallerSeed,
)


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
            update: dict[str, None] = {"litellm_budget_table": None}
            return self.row.model_copy(update=update)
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


class Db(PrismaWrapper):
    def __init__(self, team: TeamTable, memberships: MembershipTable, budgets: BudgetTable) -> None:
        self.litellm_teamtable = team
        self.litellm_teammembership = memberships
        self.litellm_budgettable = budgets


class Client(PrismaClient):
    def __init__(self, db: Db) -> None:
        self.db = db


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
    SPEND_DB_FLOOR_CACHE_TTL_SECONDS: int  # ast-grep-ignore: no-long-names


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
