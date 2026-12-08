import sys
from collections.abc import Sequence
from contextlib import redirect_stdout
from datetime import datetime
from typing import Final, Literal, TypedDict

import litellm
from fastapi.testclient import TestClient
from httpx import Response
from litellm.proxy import proxy_server
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.utils import PrismaClient
from litellm.router import Router
from litellm.types.proxy.management_endpoints.management_v1 import ProblemDetail
from litellm.types.router import ModelGroupInfo
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

PROBLEM_CONTENT_TYPE: Final = "application/problem+json"
JSON_CONTENT_TYPE: Final = "application/json"
MASTER_KEY: Final = "sk-oracle-b3193"
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
PROBLEM: Final[TypeAdapter[ProblemDetail]] = TypeAdapter(ProblemDetail)
CLIENT: Final[TestClient] = TestClient(proxy_server.app, raise_server_exceptions=False)


class GroupRecord(TypedDict):
    model_group: str | None
    providers: list[str]
    mode: str | None
    max_input_tokens: float | None
    max_output_tokens: float | None
    input_cost_per_token: float | None
    output_cost_per_token: float | None
    input_cost_per_pixel: float | None
    tpm: int | None
    rpm: int | None
    itpm: int | None
    otpm: int | None
    supports: list[str]
    supports_fast_mode: bool
    supported_openai_params: list[str] | None


class HealthRecord(TypedDict):
    model_name: str
    model_id: str | None
    status: str
    response_time_ms: float | None
    checked_at: str


class ModelHubCall(TypedDict):
    function: Literal["legacy_model_hub", "model_hub_list", "model_hub_facet"]
    groups: dict[str, GroupRecord] | None
    public_model_groups: list[str] | None
    database: bool
    health_mode: Literal["ok", "failure"]
    health: list[HealthRecord]
    query: str
    facet: str


class HealthRowJson(TypedDict):
    health_check_id: str
    model_name: str
    model_id: str | None
    status: str
    healthy_count: int
    unhealthy_count: int
    error_message: str | None
    response_time_ms: float | None
    details: JsonValue | None
    checked_by: str | None
    checked_at: datetime
    created_at: datetime
    updated_at: datetime


class ProblemAnswerJson(TypedDict):
    type: str
    title: str
    status: int
    allowed: list[str] | None


class AnswerJson(TypedDict):
    status: int
    content_type: str
    problem: ProblemAnswerJson | None
    body: JsonValue | None


class UnexpectedContentTypeError(Exception):
    ...


class FakeRouter(Router):
    def __init__(self, groups: dict[str, ModelGroupInfo]) -> None:
        super().__init__()
        self._groups = groups

    @override
    def get_model_group_info(self, model_group: str) -> ModelGroupInfo | None:
        return self._groups.get(model_group)


class FakeDatabase:
    def __init__(self, rows: Sequence[HealthRowJson], *, fails: bool) -> None:
        self._rows = tuple(rows)
        self._fails = fails

    async def query_raw(
        self,
        query: str,
        model_names: Sequence[str] | None = None,
    ) -> tuple[HealthRowJson, ...]:
        del query
        if self._fails:
            raise RuntimeError("the health table read failed")
        if model_names is None:
            return self._rows
        wanted = set(model_names)
        return tuple(row for row in self._rows if row["model_name"] in wanted)


class FakePrisma(PrismaClient):
    def __init__(self, database: FakeDatabase) -> None:
        self.db = PrismaWrapper(original_prisma=database)


def group_record(record: GroupRecord, name: str) -> ModelGroupInfo:
    model_group = record["model_group"]
    if model_group is None:
        model_group = name
    return ModelGroupInfo(
        model_group=model_group,
        providers=list(record["providers"]),
        max_input_tokens=record["max_input_tokens"],
        max_output_tokens=record["max_output_tokens"],
        input_cost_per_token=record["input_cost_per_token"],
        output_cost_per_token=record["output_cost_per_token"],
        input_cost_per_pixel=record["input_cost_per_pixel"],
        mode=record["mode"],
        tpm=record["tpm"],
        rpm=record["rpm"],
        itpm=record["itpm"],
        otpm=record["otpm"],
        supports_parallel_function_calling="parallel_function_calling" in record["supports"],
        supports_vision="vision" in record["supports"],
        supports_web_search="web_search" in record["supports"],
        supports_url_context="url_context" in record["supports"],
        supports_reasoning="reasoning" in record["supports"],
        supports_function_calling="function_calling" in record["supports"],
        supports_fast_mode=record["supports_fast_mode"],
        supported_reasoning_efforts=None,
        supported_openai_params=record["supported_openai_params"],
        configurable_clientside_auth_params=None,
    )


def router_for(groups: dict[str, GroupRecord] | None) -> Router | None:
    if groups is None:
        return None
    records = {name: group_record(record, name) for name, record in groups.items()}
    return FakeRouter(records)


def health_row(record: HealthRecord, index: int) -> HealthRowJson:
    checked_at = datetime.fromisoformat(record["checked_at"])
    return HealthRowJson(
        health_check_id=f"health-{index}",
        model_name=record["model_name"],
        model_id=record["model_id"],
        status=record["status"],
        healthy_count=0,
        unhealthy_count=0,
        error_message=None,
        response_time_ms=record["response_time_ms"],
        details=None,
        checked_by=None,
        checked_at=checked_at,
        created_at=checked_at,
        updated_at=checked_at,
    )


def database_client(call: ModelHubCall) -> PrismaClient | None:
    if not call["database"]:
        return None
    rows = [health_row(record, index) for index, record in enumerate(call["health"])]
    fails = call["health_mode"] == "failure"
    return FakePrisma(FakeDatabase(rows, fails=fails))


def request_url(call: ModelHubCall) -> str:
    function = call["function"]
    if function == "model_hub_facet":
        path = f"/public/v1/model_hub/{call['facet']}"
    elif function == "legacy_model_hub":
        path = "/public/model_hub"
    else:
        path = "/public/v1/model_hub"
    query = call["query"]
    if query == "":
        return path
    return f"{path}?{query}"


def problem_answer(document: ProblemDetail) -> ProblemAnswerJson:
    return ProblemAnswerJson(
        type=document.type,
        title=document.title,
        status=document.status,
        allowed=document.allowed,
    )


def answer(response: Response) -> AnswerJson:
    content_type = response.headers.get("content-type")
    if content_type is None:
        raise UnexpectedContentTypeError("the response carries no content type")
    if content_type == PROBLEM_CONTENT_TYPE:
        document = PROBLEM.validate_json(response.text)
        return AnswerJson(
            status=response.status_code,
            content_type=content_type,
            problem=problem_answer(document),
            body=None,
        )
    if content_type != JSON_CONTENT_TYPE:
        raise UnexpectedContentTypeError(f"unexpected content type: {content_type}")
    body = JSON.validate_json(response.text)
    return AnswerJson(
        status=response.status_code,
        content_type=content_type,
        problem=None,
        body=body,
    )


def observe(call: ModelHubCall) -> AnswerJson:
    saved_router = proxy_server.llm_router
    saved_client = proxy_server.prisma_client
    saved_groups = litellm.public_model_groups
    saved_master_key = proxy_server.master_key
    proxy_server.llm_router = router_for(call["groups"])
    proxy_server.prisma_client = database_client(call)
    proxy_server.master_key = MASTER_KEY
    litellm.public_model_groups = call["public_model_groups"]
    try:
        response = CLIENT.get(
            request_url(call),
            headers={"Authorization": f"Bearer {MASTER_KEY}"},
        )
        return answer(response)
    finally:
        proxy_server.llm_router = saved_router
        proxy_server.prisma_client = saved_client
        proxy_server.master_key = saved_master_key
        litellm.public_model_groups = saved_groups


def run(input_value: ModelHubCall) -> AnswerJson:
    with redirect_stdout(sys.stderr):
        return observe(input_value)
