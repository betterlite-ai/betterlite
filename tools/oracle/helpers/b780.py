import sys
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime, tzinfo, timezone
from types import ModuleType
from typing import Final, TypeAlias, TypeVar, overload

from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import LitellmUserRoles, ProxyException, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import key_management_endpoints
from litellm.proxy.management_endpoints.key_management_endpoints import router
from litellm.proxy.utils import hash_token as litellm_hash_token
from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict, override

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
EXPECTED_TTL: Final = 60
FLOOR_TTL: Final = 5


class Caller(TypedDict):
    user_id: str | None
    user_role: str | None


class TeamFields(TypedDict):
    team_id: str
    admins: list[str]


class RecordFields(TypedDict, total=False):
    spend: float
    max_budget: float
    budget_max_budget: float
    budget_limits: list[dict[str, JsonValue]]
    team_id: str


class Input(TypedDict):
    key: str
    body: dict[str, JsonValue]
    caller: Caller
    record: RecordFields | None
    team: TeamFields | None
    now: str
    database: NotRequired[bool]
    fail_find: NotRequired[bool]
    fail_spend: NotRequired[bool]
    fail_windows: NotRequired[bool]
    fail_redis: NotRequired[bool]


class EventFields(TypedDict):
    kind: str
    hashed: NotRequired[str]
    spend: NotRequired[float]
    windows: NotRequired[JsonValue]
    team_id: NotRequired[str]
    key: NotRequired[str]
    value: NotRequired[float | None]
    ttl: NotRequired[float | None]


class Answer(TypedDict):
    status: int
    body: JsonValue
    events: list[EventFields]


class TokenWhere(TypedDict):
    token: str


class TeamWhere(TypedDict):
    team_id: str


class WriteData(TypedDict, total=False):
    spend: float
    budget_limits: str


class PubMessage(TypedDict):
    cache_key: str
    new_value: NotRequired[float]
    ttl: NotRequired[float]


JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
TOKEN: Final[TypeAdapter[TokenWhere]] = TypeAdapter(TokenWhere)
TEAM_KEY: Final[TypeAdapter[TeamWhere]] = TypeAdapter(TeamWhere)
WRITE: Final[TypeAdapter[WriteData]] = TypeAdapter(WriteData)
PUBLISHED: Final[TypeAdapter[PubMessage]] = TypeAdapter(PubMessage)
LITELLM_TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)


class EventLog:
    def __init__(self) -> None:
        self.events: list[EventFields] = []

    def record(self, event: EventFields) -> None:
        self.events.append(event)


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
        self.log.record({"kind": "find", "hashed": token})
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
            self.log.record({"kind": "spend_write", "hashed": token, "spend": spend})
            if self.fail_spend:
                return None
            return self.updated
        limits = written.get("budget_limits")
        window_text = "" if limits is None else limits
        self.log.record(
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
        self.log.record({"kind": "team_read", "team_id": team_id})
        if self.team is None:
            return None
        members: list[dict[str, JsonValue]] = [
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
        self.log.record(
            {"kind": "memory", "key": key, "value": value, "ttl": float(ttl)}
        )


class RedisTier:
    def __init__(self, log: EventLog, failing: bool) -> None:
        self.log = log
        self.failing = failing

    async def async_set_cache(self, key: str, value: float, ttl: float) -> None:
        self.log.record({"kind": "redis", "key": key, "value": value, "ttl": float(ttl)})
        if self.failing:
            raise RuntimeError("injected redis failure")


class SpendCache:
    def __init__(self, log: EventLog, failing: bool) -> None:
        self.in_memory_cache = InMemoryTier(log)
        self.redis_cache: RedisTier | None = RedisTier(log, failing)


class PubSubClient:
    def __init__(self, log: EventLog) -> None:
        self.log = log

    async def publish(self, channel: str, message: str) -> None:
        del channel
        published = PUBLISHED.validate_json(message)
        self.log.record(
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

    def init_pubsub_client(self) -> PubSubClient:
        return PubSubClient(self.log)


class RecordingCache(UserApiKeyCache):
    def __init__(self, log: EventLog) -> None:
        super().__init__()
        self.log = log

    @override
    def delete_cache(self, key: str) -> None:
        self.log.record({"kind": "evict", "hashed": key})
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


class ServiceLogger:
    async def async_service_success_hook(self, **kwargs: object) -> None:
        del kwargs

    async def async_service_failure_hook(self, **kwargs: object) -> None:
        del kwargs


class UsageDualCache:
    redis_cache: None = None

    async def async_delete_cache(self, key: str) -> None:
        del key


class UsageCache:
    def __init__(self) -> None:
        self.dual_cache = UsageDualCache()


class ProxyLogging:
    def __init__(self) -> None:
        self.service_logging_obj = ServiceLogger()
        self.internal_usage_cache = UsageCache()


class ProxyServer(ModuleType):
    prisma_client: Prisma | None = None
    proxy_logging_obj: ProxyLogging | None = None
    user_api_key_cache: RecordingCache | None = None
    spend_counter_cache: SpendCache | None = None
    redis_usage_cache: RedisUsage | None = None
    proxy_config: ProxyConfig | None = None
    general_settings: dict[str, JsonValue]
    SPEND_DB_FLOOR_CACHE_TTL_SECONDS: int = FLOOR_TTL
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


AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
AuthCheck: TypeAlias = Callable[..., object]
_Default = TypeVar("_Default")


class Overrides(dict[AuthCheck, AuthAnswer]):
    def __init__(self, answer: AuthAnswer) -> None:
        super().__init__()
        self.answer = answer

    def __bool__(self) -> bool:
        return True

    @overload
    def get(self, key: AuthCheck, default: None = None, /) -> AuthAnswer | None: ...

    @overload
    def get(self, key: AuthCheck, default: AuthAnswer, /) -> AuthAnswer: ...

    @overload
    def get(self, key: AuthCheck, default: _Default, /) -> AuthAnswer | _Default: ...

    @override
    def get(self, key: AuthCheck, default: _Default | None = None, /) -> AuthAnswer | _Default:
        del key, default
        return self.answer


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, answer: AuthAnswer) -> None:
        super().__init__()
        self.dependency_overrides = Overrides(answer)
        self.include_router(router)


def key_row(fields: RecordFields | None) -> KeyRow | None:
    if fields is None:
        return None
    budget_max = fields.get("budget_max_budget")
    relation = None if budget_max is None else BudgetRelation(max_budget=budget_max)
    return KeyRow(
        spend=fields.get("spend"),
        max_budget=fields.get("max_budget"),
        team_id=fields.get("team_id"),
        budget_limits=fields.get("budget_limits"),
        litellm_budget_table=relation,
    )


def updated_row(row: KeyRow | None) -> UpdatedRow | None:
    if row is None:
        return None
    return UpdatedRow(max_budget=row.max_budget, budget_reset_at=None)


def build_auth(caller: Caller) -> UserAPIKeyAuth:
    role = caller["user_role"]
    parsed = None if role is None else LitellmUserRoles(role)
    auth = UserAPIKeyAuth(user_id=caller["user_id"], user_role=parsed)
    return auth


def proxy_body(failure: ProxyException) -> JsonValue:
    detail: JsonValue = {
        "message": failure.message,
        "type": failure.type,
        "param": failure.param,
        "code": failure.code,
    }
    return {"error": detail}


def request(input_value: Input, answer: UserAPIKeyAuth, log: EventLog) -> Answer:
    row = key_row(input_value["record"])
    key_table = KeyTable(
        row=row,
        log=log,
        fail_find=input_value.get("fail_find") is True,
        fail_spend=input_value.get("fail_spend") is True,
        fail_windows=input_value.get("fail_windows") is True,
        updated=updated_row(row),
    )
    prisma = Prisma(key_table, TeamTable(team=input_value["team"], log=log))
    module = ProxyServer(PROXY_MODULE)
    module.hash_token = litellm_hash_token
    module.general_settings = {}
    module.proxy_config = ProxyConfig(config={})
    module.proxy_logging_obj = ProxyLogging()
    if input_value.get("database") is not False:
        module.prisma_client = prisma
    module.user_api_key_cache = RecordingCache(log)
    module.spend_counter_cache = SpendCache(log, input_value.get("fail_redis") is True)
    module.redis_usage_cache = RedisUsage(log)
    saved = install_proxy(module)
    frozen = FrozenNow(datetime.fromisoformat(input_value["now"]))
    key_management_endpoints.datetime = frozen  # type: ignore[assignment]  # pyright: ignore[reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L6107-L6131
    try:
        app = App(lambda: answer)
        client = TestClient(app, raise_server_exceptions=True)
        path = f"/key/{input_value['key']}/reset_spend"
        try:
            response = client.post(path, json=input_value["body"])
        except ProxyException as failure:
            return {"status": 500, "body": proxy_body(failure), "events": log.events}
        body = JSON.validate_json(response.content)
        return {"status": response.status_code, "body": body, "events": log.events}
    finally:
        key_management_endpoints.datetime = datetime
        restore_proxy(saved)


def run(input_value: Input) -> Answer:
    log = EventLog()
    answer = build_auth(input_value["caller"])
    outcome = request(input_value, answer, log)
    return outcome
