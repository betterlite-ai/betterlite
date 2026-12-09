from collections.abc import AsyncIterator, Callable
from typing import Final, Required, TypeAlias, TypedDict, cast
from urllib.parse import urlencode

import litellm
import litellm.proxy.proxy_server as proxy
from fastapi import FastAPI
from fastapi.exceptions import RequestValidationError
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, ProxyException, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.management_endpoints.daily_activity_routes import (
    get_daily_activity_prisma_client as prisma_dependency,
)
from litellm.proxy.management_endpoints.daily_activity_routes import (
    get_daily_activity_repository,
    router,
)
from litellm.types.repositories.daily_activity import DailyActivityScope, ExportRow, ExportType
from pydantic import JsonValue, TypeAdapter
from starlette.types import ExceptionHandler

litellm.suppress_debug_info = True
proxy.master_key = "sk-oracle-master"

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
Dependency: TypeAlias = Callable[[], object]


class Caller(TypedDict):
    user_id: str | None
    user_role: str


class Row(TypedDict):
    date: str
    entity_id: str
    entity_alias: str | None
    api_key: str | None
    key_alias: str | None
    user_id: str | None
    user_email: str | None
    model: str | None
    spend: float
    flat_cost: float
    prompt_tokens: int
    completion_tokens: int
    api_requests: int
    successful_requests: int
    failed_requests: int
    cache_read_input_tokens: int
    cache_creation_input_tokens: int


class Call(TypedDict, total=False):
    method: Required[str]
    path: Required[str]
    query: dict[str, str]
    caller: Caller
    connected: bool
    rows: list[Row]


class Input(TypedDict):
    calls: list[Call]


class Answer(TypedDict):
    status: int
    content_type: str | None
    cache_control: str | None
    content_disposition: str | None
    allow: str | None
    body: JsonValue


# B729's export_rows behind the route's repository dependency, handing the call's rows in order
class FakeRepository:
    def __init__(self, rows: list[ExportRow]) -> None:
        self.rows: list[ExportRow] = rows

    async def export_rows(
        self, scope: DailyActivityScope, *, export_type: ExportType
    ) -> AsyncIterator[ExportRow]:
        del scope, export_type
        for row in self.rows:
            yield row


class PrismaStub:
    ...


def caller_of(call: Call) -> UserAPIKeyAuth | None:
    caller = call.get("caller")
    if caller is None:
        return None
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=LitellmUserRoles(caller["user_role"]),
    )


def url_for(call: Call) -> str:
    query = call.get("query")
    if not query:
        return call["path"]
    return f"{call['path']}?{urlencode(query)}"


# the daily activity routes with the call's database, repository and caller in place of the proxy's
class App(FastAPI):
    dependency_overrides: dict[Dependency, Dependency]

    def __init__(self, call: Call) -> None:
        super().__init__()
        self.caller = caller_of(call)
        rows = call.get("rows")
        self.repository = FakeRepository(
            [ExportRow(**row) for row in rows] if rows is not None else []
        )
        overrides: dict[Dependency, Dependency] = {}
        if call.get("connected") is not False:
            overrides[get_daily_activity_repository] = self.repository_answer
            overrides[prisma_dependency] = self.prisma_answer
        if self.caller is not None:
            overrides[cast(Dependency, user_api_key_auth)] = self.caller_answer  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3432-L3441
        self.dependency_overrides = overrides
        self.add_exception_handler(
            cast(type[Exception], ProxyException),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
            cast(ExceptionHandler, proxy.openai_exception_handler),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L1892-L1910
        )
        self.add_exception_handler(
            cast(type[Exception], RequestValidationError),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2034-L2046
            cast(ExceptionHandler, proxy.otel_request_validation_exception_handler),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2034-L2046
        )
        self.include_router(router)

    def repository_answer(self) -> FakeRepository:
        return self.repository

    def prisma_answer(self) -> PrismaStub:
        return PrismaStub()

    def caller_answer(self) -> UserAPIKeyAuth | None:
        return self.caller


def answer_for(call: Call) -> Answer:
    response = TestClient(App(call), raise_server_exceptions=False).request(
        call["method"], url_for(call)
    )
    content_type = response.headers.get("content-type")
    body: JsonValue = (
        JSON.validate_json(response.content)
        if content_type == "application/json"
        else response.content.decode()
    )
    return {
        "status": response.status_code,
        "content_type": content_type,
        "cache_control": response.headers.get("cache-control"),
        "content_disposition": response.headers.get("content-disposition"),
        "allow": response.headers.get("allow"),
        "body": body,
    }


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
