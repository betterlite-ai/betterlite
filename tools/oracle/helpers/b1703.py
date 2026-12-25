import asyncio
import contextlib
import io
import sys
from types import ModuleType
from typing import Final, NotRequired, TypedDict

from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.list_api.common import PROBLEM_CONTENT_TYPE, ManagementProblem
from litellm.proxy.management_endpoints.management_v1.budgets import list_budgets
from pydantic import JsonValue, TypeAdapter
from starlette.requests import Request
from starlette.types import Scope

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
BUDGETS_PATH: Final = "/management/v1/budgets"
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
AUTH: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)


class Row(TypedDict):
    budget_id: str
    max_budget: JsonValue
    soft_budget: JsonValue
    tpm_limit: JsonValue
    rpm_limit: JsonValue
    tpd_limit: JsonValue
    budget_duration: JsonValue
    budget_reset_at: JsonValue
    created_at: str
    updated_at: str


class Input(TypedDict):
    caller_role: NotRequired[str]
    database: bool
    fail: bool
    total: int
    rows: list[Row]
    query: str


class ProblemView(TypedDict):
    type: str
    status: int
    allowed: list[str] | None


class Answer(TypedDict):
    status: int
    content_type: str
    problem: ProblemView | None
    body: JsonValue


# budgets.py only reads prisma_client.db.query_raw, so the fake serves the case's count and rows
class FakeDatabase:
    def __init__(self, scenario: Input) -> None:
        self.scenario = scenario

    async def query_raw(self, query: str, *params: JsonValue) -> JsonValue:
        del params
        if self.scenario["fail"]:
            raise RuntimeError("the budget table is unavailable")
        if "COUNT(*)" in query:
            return [{"count": self.scenario["total"]}]
        return JSON.validate_python(self.scenario["rows"])


class FakePrismaClient:
    def __init__(self, scenario: Input) -> None:
        self.db = FakeDatabase(scenario)


# budgets.py reads prisma_client off this module at call time
class ProxyServer(ModuleType):
    prisma_client: FakePrismaClient | None


def caller_record(scenario: Input) -> UserAPIKeyAuth:
    payload: dict[str, JsonValue] = {}
    role = scenario.get("caller_role")
    if role is not None:
        payload["user_role"] = role
    return AUTH.validate_python(payload)


def request_for(scenario: Input) -> Request:
    headers: list[tuple[bytes, bytes]] = []
    scope: Scope = {
        "type": "http",
        "method": "GET",
        "path": BUDGETS_PATH,
        "query_string": scenario["query"].encode(),
        "headers": headers,
    }
    return Request(scope=scope)


async def answer_scenario(scenario: Input) -> Answer:
    proxy = ProxyServer(PROXY_MODULE)
    proxy.prisma_client = FakePrismaClient(scenario) if scenario["database"] else None
    sys.modules[PROXY_MODULE] = proxy
    try:
        response = await list_budgets(request_for(scenario), caller_record(scenario))
    except ManagementProblem as failure:
        problem = failure.problem
        return {
            "status": problem.status,
            "content_type": PROBLEM_CONTENT_TYPE,
            "problem": {
                "type": problem.type,
                "status": problem.status,
                "allowed": problem.allowed,
            },
            "body": None,
        }
    return {
        "status": 200,
        "content_type": "application/json",
        "problem": None,
        "body": JSON.validate_json(response.model_dump_json(by_alias=True)),
    }


def run(input_value: Input) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        answer = asyncio.run(answer_scenario(input_value))
    return JSON.validate_python(answer)
