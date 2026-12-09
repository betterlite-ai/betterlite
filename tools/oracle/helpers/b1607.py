from collections.abc import Awaitable, Callable
from datetime import UTC, datetime
from typing import Final, Literal, NamedTuple, NotRequired, TypeAlias, TypedDict, cast

from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.proxy import proxy_server
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.management_endpoints import tool_management_endpoints
from litellm.proxy.utils import PrismaClient
from pydantic import BaseModel, JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]


class SpendSeed(TypedDict):
    tool_name: str
    spend: int | float
    total_tokens: int
    request_count: int


class DailySeed(TypedDict):
    date: str
    tool_name: str
    spend: int | float
    request_count: int


class SpendScenario(TypedDict):
    role: str
    query: str
    by_tool: list[SpendSeed]
    daily: list[DailySeed]


class IndexSeed(TypedDict):
    request_id: str
    tool_name: str
    start_time: str


class LogSeed(TypedDict):
    request_id: str
    start_time: str
    model: NotRequired[str]
    spend: int | float
    total_tokens: int
    messages: NotRequired[JsonValue]
    proxy_server_request: NotRequired[JsonValue]


class LogsScenario(TypedDict):
    tool_name: str
    query: str
    index_rows: list[IndexSeed]
    spend_logs: list[LogSeed]


class SpendInput(TypedDict):
    operation: Literal["spend"]
    scenarios: list[SpendScenario]


class LogsInput(TypedDict):
    operation: Literal["logs"]
    scenarios: list[LogsScenario]


Input = SpendInput | LogsInput


class Answer(TypedDict):
    status: int
    body: JsonValue


class TimeFilter(BaseModel):
    gte: datetime | None = None
    lte: datetime | None = None


class LogWhere(BaseModel):
    tool_name: str
    start_time: TimeFilter | None = None


LOGS_WHERE: Final[TypeAdapter[LogWhere]] = TypeAdapter(LogWhere)


class DailyRow(NamedTuple):
    date: str
    tool_name: str
    spend: int | float
    request_count: int


class IndexRow(NamedTuple):
    request_id: str


class SpendLogRow:
    def __init__(self, seed: LogSeed) -> None:
        self.request_id = seed["request_id"]
        self.startTime = datetime.fromisoformat(seed["start_time"]).replace(tzinfo=UTC)
        self.model: str | None = seed.get("model")
        self.spend = seed["spend"]
        self.total_tokens = seed["total_tokens"]
        self.messages: JsonValue = seed.get("messages")
        self.proxy_server_request: JsonValue = seed.get("proxy_server_request")


def within_bounds(seed: IndexSeed, start: TimeFilter | None) -> bool:
    moment = datetime.fromisoformat(seed["start_time"]).replace(tzinfo=UTC)
    if start is None:
        return True
    if start.gte is not None and moment < start.gte:
        return False
    return not (start.lte is not None and moment > start.lte)


class DailyTable:
    def __init__(self, scenario: SpendScenario) -> None:
        self.by_tool = scenario["by_tool"]
        self.daily = scenario["daily"]
        self.top: list[str] = []

    async def group_by(self, *, take: int, **kwargs: JsonValue) -> list[dict[str, JsonValue]]:
        del kwargs
        chosen = self.by_tool[:take]
        self.top = [seed["tool_name"] for seed in chosen]
        rows: list[dict[str, JsonValue]] = []
        for seed in chosen:
            sums: dict[str, JsonValue] = {
                "spend": seed["spend"],
                "total_tokens": seed["total_tokens"],
                "request_count": seed["request_count"],
            }
            rows.append({"tool_name": seed["tool_name"], "_sum": sums})
        return rows

    async def find_many(self, **kwargs: JsonValue) -> list[DailyRow]:
        del kwargs
        return [
            DailyRow(
                date=seed["date"],
                tool_name=seed["tool_name"],
                spend=seed["spend"],
                request_count=seed["request_count"],
            )
            for seed in self.daily
            if seed["tool_name"] in self.top
        ]


class IndexTable:
    def __init__(self, scenario: LogsScenario) -> None:
        self.scenario = scenario

    def matching(self, where: dict[str, JsonValue]) -> list[IndexSeed]:
        filters = LOGS_WHERE.validate_python(where)
        return [
            seed
            for seed in self.scenario["index_rows"]
            if seed["tool_name"] == filters.tool_name
            and within_bounds(seed, filters.start_time)
        ]

    async def count(self, *, where: dict[str, JsonValue]) -> int:
        rows = self.matching(where)
        return len(rows)

    async def find_many(
        self,
        *,
        where: dict[str, JsonValue],
        skip: int,
        take: int,
        **kwargs: JsonValue,
    ) -> list[IndexRow]:
        del kwargs
        chosen = self.matching(where)
        page = chosen[skip:]
        return [IndexRow(request_id=seed["request_id"]) for seed in page[:take]]


class SpendLogsTable:
    def __init__(self, scenario: LogsScenario) -> None:
        self.rows = [SpendLogRow(seed) for seed in scenario["spend_logs"]]

    async def find_many(
        self, *, where: dict[str, JsonValue], **kwargs: JsonValue
    ) -> list[SpendLogRow]:
        del kwargs, where
        return self.rows


class FakeDb:
    def __init__(self, daily: DailyTable, index: IndexTable, logs: SpendLogsTable) -> None:
        self.litellm_dailytoolspend = daily
        self.litellm_spendlogtoolindex = index
        self.litellm_spendlogs = logs


class FakePrisma:
    def __init__(self, database: FakeDb) -> None:
        self.db = database


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        override: AuthCheck = cast(AuthCheck, user_api_key_auth)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3432-L3441
        self.dependency_overrides = {override: self.auth}
        self.include_router(tool_management_endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def install(database: FakeDb) -> None:
    connection: PrismaClient | None = cast(PrismaClient | None, FakePrisma(database))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2609
    proxy_server.prisma_client = connection


def response_answer(status: int, content: bytes) -> Answer:
    body = JSON.validate_json(content)
    return Answer(status=status, body=body)


def spend_answer(scenario: SpendScenario) -> Answer:
    empty = LogsScenario(tool_name="", query="", index_rows=[], spend_logs=[])
    install(FakeDb(DailyTable(scenario), IndexTable(empty), SpendLogsTable(empty)))
    caller = UserAPIKeyAuth(user_id="b1607", user_role=LitellmUserRoles(scenario["role"]))
    client = TestClient(App(caller), raise_server_exceptions=False)
    response = client.get(f"/v1/tool/spend?{scenario['query']}")
    return response_answer(response.status_code, response.content)


def logs_answer(scenario: LogsScenario) -> Answer:
    empty = SpendScenario(role="proxy_admin", query="", by_tool=[], daily=[])
    install(FakeDb(DailyTable(empty), IndexTable(scenario), SpendLogsTable(scenario)))
    caller = UserAPIKeyAuth(user_id="b1607", user_role=LitellmUserRoles.PROXY_ADMIN)
    client = TestClient(App(caller), raise_server_exceptions=False)
    path = f"/v1/tool/{scenario['tool_name']}/logs?{scenario['query']}"
    response = client.get(path)
    return response_answer(response.status_code, response.content)


def run(input_value: Input) -> list[Answer]:
    if input_value["operation"] == "spend":
        return [spend_answer(scenario) for scenario in input_value["scenarios"]]
    return [logs_answer(scenario) for scenario in input_value["scenarios"]]
