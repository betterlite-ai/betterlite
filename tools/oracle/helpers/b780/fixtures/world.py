import sys
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime, tzinfo
from types import ModuleType

from litellm._service_logger import ServiceLogging
from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from pydantic import JsonValue
from typing_extensions import override

from .types import (
    FLOOR_TTL,
    JSON,
    LITELLM_TEAM,
    PROXY_MODULE,
    PUBLISHED,
    TEAM_KEY,
    TOKEN,
    WRITE,
    EventFields,
    TeamFields,
)


class EventLog:
    def __init__(self) -> None:
        self.events: list[EventFields] = []


@dataclass
class BudgetRelation:
    max_budget: float | None


@dataclass
class KeyRow:
    spend: float | None
    max_budget: float | None
    team_id: str | None
    budget_limits: list[dict[str, JsonValue]] | None
    litellm_budget_table: BudgetRelation | None


@dataclass
class UpdatedRow:
    max_budget: float | None
    budget_reset_at: str | None


@dataclass
class KeyTable:
    row: KeyRow | None
    log: EventLog
    fail_find: bool = False
    fail_spend: bool = False
    fail_windows: bool = False
    updated: UpdatedRow | None = None

    async def find_unique(
        self, where: dict[str, JsonValue], include: dict[str, JsonValue]
    ) -> KeyRow | None:
        del include
        token = TOKEN.validate_python(where)["token"]
        self.log.events.append({"kind": "find", "hashed": token})
        if self.fail_find:
            raise RuntimeError("injected find failure")
        return self.row

    async def update(
        self, where: dict[str, JsonValue], data: dict[str, JsonValue]
    ) -> UpdatedRow | None:
        token = TOKEN.validate_python(where)["token"]
        written = WRITE.validate_python(data)
        spend = written.get("spend")
        if spend is not None:
            self.log.events.append({"kind": "spend_write", "hashed": token, "spend": spend})
            if self.fail_spend:
                return None
            return self.updated
        limits = written.get("budget_limits")
        window_text = "" if limits is None else limits
        self.log.events.append(
            {"kind": "window_write", "hashed": token, "windows": JSON.validate_json(window_text)}
        )
        if self.fail_windows:
            raise RuntimeError("injected window write failure")
        return self.updated


@dataclass
class TeamTable:
    team: TeamFields | None
    log: EventLog

    async def find_unique(
        self, where: dict[str, JsonValue], include: dict[str, JsonValue]
    ) -> LiteLLM_TeamTable | None:
        del include
        team_id = TEAM_KEY.validate_python(where)["team_id"]
        self.log.events.append({"kind": "team_read", "team_id": team_id})
        if self.team is None:
            return None
        members: list[JsonValue] = [
            {"user_id": admin, "role": "admin"} for admin in self.team["admins"]
        ]
        fields: dict[str, JsonValue] = {
            "team_id": self.team["team_id"],
            "members_with_roles": members,
        }
        return LITELLM_TEAM.validate_python(fields)


class Prisma:
    def __init__(self, key_table: KeyTable, team_table: TeamTable) -> None:
        self.db: Prisma = self
        self.writer_db: Prisma = self
        self.litellm_verificationtoken = key_table
        self.litellm_teamtable = team_table


class InMemoryTier:
    def __init__(self, log: EventLog) -> None:
        self.log = log

    def set_cache(self, key: str, value: float, ttl: float) -> None:
        self.log.events.append(
            {"kind": "memory", "key": key, "value": value, "ttl": float(ttl)}
        )


class RedisTier:
    def __init__(self, log: EventLog, failing: bool) -> None:  # noqa: FBT001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/caching/redis_cache.py#L1085
        self.log = log
        self.failing = failing

    async def async_set_cache(self, key: str, value: float, ttl: float) -> None:
        self.log.events.append({"kind": "redis", "key": key, "value": value, "ttl": float(ttl)})
        if self.failing:
            raise RuntimeError("injected redis failure")


class SpendCache:
    def __init__(self, log: EventLog, failing: bool) -> None:  # noqa: FBT001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/caching/redis_cache.py#L604
        self.in_memory_cache = InMemoryTier(log)
        self.redis_cache: RedisTier | None = RedisTier(log, failing)


class PubSubClient:
    def __init__(self, log: EventLog) -> None:
        self.log = log

    async def publish(self, channel: str, message: str) -> None:
        del channel
        published = PUBLISHED.validate_json(message)
        self.log.events.append(
            {
                "kind": "publish",
                "key": published["cache_key"],
                "value": published.get("new_value"),
                "ttl": published.get("ttl"),
            }
        )


class RedisUsage:
    namespace: str | None = None

    def __init__(self, log: EventLog) -> None:
        self.log = log

    def init_pubsub_client(self) -> PubSubClient:  # ast-grep-ignore: no-one-line-functions
        return PubSubClient(self.log)


class RecordingCache(UserApiKeyCache):
    def __init__(self, log: EventLog) -> None:
        super().__init__()
        self.log = log

    @override
    def delete_cache(self, key: str) -> None:
        self.log.events.append({"kind": "evict", "hashed": key})
        super().delete_cache(key)


class FrozenNow:
    def __init__(self, moment: datetime) -> None:
        self.moment = moment

    def now(self, tz: tzinfo | None = None) -> datetime:
        if tz is None:
            return self.moment
        return self.moment.astimezone(tz)


@dataclass
class ProxyConfig:
    config: dict[str, JsonValue]


class UsageDualCache:
    redis_cache: None = None

    async def async_delete_cache(self, **_kwargs: JsonValue) -> None: ...


class UsageCache:
    def __init__(self) -> None:
        self.dual_cache = UsageDualCache()


class ProxyLogging:
    def __init__(self) -> None:
        self.service_logging_obj = ServiceLogging()
        self.internal_usage_cache = UsageCache()


class ProxyServer(ModuleType):
    prisma_client: Prisma | None = None
    proxy_logging_obj: ProxyLogging | None = None
    user_api_key_cache: RecordingCache | None = None
    spend_counter_cache: SpendCache | None = None
    redis_usage_cache: RedisUsage | None = None
    proxy_config: ProxyConfig | None = None
    general_settings: dict[str, JsonValue]
    SPEND_DB_FLOOR_CACHE_TTL_SECONDS: int = FLOOR_TTL  # ast-grep-ignore: no-long-names
    hash_token: Callable[[str], str]


def install_proxy(module: ProxyServer) -> ModuleType | None:
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = module
    return saved


def restore_proxy(saved: ModuleType | None) -> None:
    if saved is None:
        del sys.modules[PROXY_MODULE]
        return
    sys.modules[PROXY_MODULE] = saved
