import asyncio
import datetime as dt
import logging
import sys
from collections.abc import Generator, Mapping, Sequence
from contextlib import contextmanager
from types import ModuleType
from typing import Final, Literal, NotRequired, TypedDict

from litellm.constants import LITELLM_PROXY_ADMIN_NAME
from litellm.models.model import LiteLLM_ProxyModelTable
from litellm.proxy._types import (
    BlockModelRequest,
    LitellmUserRoles,
    ProxyException,
    ReconcileOutcome,
    UserAPIKeyAuth,
)
from litellm.proxy.management_endpoints.model_management_endpoints import (
    block_model,
    unblock_model,
)
from pydantic import JsonValue, TypeAdapter
from starlette.requests import Request

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
HELPER_LOGGER: Final = logging.getLogger("betterlite.oracle.b1214")
HELPER_LOGGER.addHandler(logging.NullHandler())
HELPER_LOGGER.propagate = False
SCOPE: Final[dict[str, str]] = {"type": "http", "method": "POST", "path": "/model/block"}
REQUEST: Final = Request(scope=SCOPE)


class CallerInput(TypedDict):
    user_id: str | None
    is_proxy_admin: bool


class ReloadInput(TypedDict):
    still_desired: list[str] | None
    live_after: list[str] | None


class RowInput(TypedDict):
    model_id: str
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: dict[str, JsonValue] | None
    blocked: bool


class Input(TypedDict):
    action: Literal["block", "unblock"]
    model_id: str
    store_model_in_db: bool
    caller: CallerInput
    row: NotRequired[RowInput | None]
    router_ids: NotRequired[list[str]]
    reload: ReloadInput


class RowReport(TypedDict):
    model_id: str
    blocked: bool
    updated_by: JsonValue


class ErrorReport(TypedDict):
    message: str
    type: str
    param: str | None
    code: str


class Report(TypedDict):
    row: RowReport | None
    stored: RowReport | None
    error: ErrorReport | None


class RouterModelInfo(TypedDict):
    id: str
    db_model: bool


class RouterModel(TypedDict):
    model_name: str
    litellm_params: dict[str, str]
    model_info: RouterModelInfo


class FakeModelTable:
    row: LiteLLM_ProxyModelTable | None
    written: bool

    def __init__(self, row: RowInput | None) -> None:
        self.row = None if row is None else LiteLLM_ProxyModelTable(
            model_id=row["model_id"],
            model_name=row["model_name"],
            litellm_params=row["litellm_params"],
            model_info=row["model_info"],
            blocked=row["blocked"],
        )
        self.written = False

    async def find_unique(self, *, where: Mapping[str, str]) -> LiteLLM_ProxyModelTable | None:
        del where
        return self.row

    async def update(
        self, *, where: Mapping[str, str], data: Mapping[str, dt.datetime | JsonValue]
    ) -> LiteLLM_ProxyModelTable:
        del where
        if self.row is None:
            raise RuntimeError("the model row is absent")
        updates: dict[str, dt.datetime | JsonValue] = {
            "blocked": data["blocked"],
            "updated_by": data["updated_by"],
            "updated_at": data["updated_at"],
        }
        updated = self.row.model_copy(update=updates)
        self.row = updated
        self.written = True
        return updated


class FakeDatabase:
    litellm_proxymodeltable: FakeModelTable

    def __init__(self, table: FakeModelTable) -> None:
        self.litellm_proxymodeltable = table


class FakePrismaClient:
    db: FakeDatabase

    def __init__(self, database: FakeDatabase) -> None:
        self.db = database


class FakeRouter:
    model_list: list[RouterModel]
    deleted: list[str]
    auto_routers: dict[str, logging.Logger]
    complexity_routers: dict[str, logging.Logger]
    adaptive_routers: dict[str, logging.Logger]
    quality_routers: dict[str, logging.Logger]

    def __init__(self, model_ids: Sequence[str]) -> None:
        self.model_list = [
            RouterModel(
                model_name=model_id,
                litellm_params={"model": "openai/gpt-4o"},
                model_info=RouterModelInfo(id=model_id, db_model=True),
            )
            for model_id in model_ids
        ]
        self.deleted = []
        self.auto_routers = {}
        self.complexity_routers = {}
        self.adaptive_routers = {}
        self.quality_routers = {}

    def get_model_ids(self) -> list[str]:
        return [
            model["model_info"]["id"]
            for model in self.model_list
        ]

    def get_deployment(self, *, model_id: str) -> RouterModel | None:
        for model in self.model_list:
            if model["model_info"]["id"] == model_id:
                return model
        return None

    def delete_deployment(self, **fields: str) -> None:
        model_id = fields["id"]
        self.deleted.append(model_id)
        self.model_list = [
            model for model in self.model_list if model["model_info"]["id"] != model_id
        ]


class ReloadConfig:
    outcome: ReconcileOutcome

    def __init__(self, outcome: ReconcileOutcome) -> None:
        self.outcome = outcome

    async def _add_deployment_locked(
        self, *, prisma_client: FakePrismaClient, proxy_logging_obj: logging.Logger
    ) -> ReconcileOutcome:
        del prisma_client, proxy_logging_obj
        return self.outcome


class ProxyServer(ModuleType):
    llm_router: FakeRouter | None = None
    prisma_client: FakePrismaClient | None = None
    proxy_config: ReloadConfig | None = None
    proxy_logging_obj: logging.Logger | None = None
    verbose_proxy_logger: logging.Logger | None = None
    MODEL_RECONCILE_LOCK: asyncio.Lock | None = None
    litellm_proxy_admin_name: str = LITELLM_PROXY_ADMIN_NAME
    store_model_in_db: bool = False
    premium_user: bool = False
    redis_usage_cache: None = None


@contextmanager
def fake_proxy(
    router: FakeRouter,
    database: FakePrismaClient,
    reload: ReloadConfig,
    *,
    store_model_in_db: bool,
) -> Generator[None]:
    proxy_server = ProxyServer(PROXY_MODULE)
    proxy_server.llm_router = router
    proxy_server.prisma_client = database
    proxy_server.proxy_config = reload
    proxy_server.proxy_logging_obj = HELPER_LOGGER
    proxy_server.verbose_proxy_logger = HELPER_LOGGER
    proxy_server.MODEL_RECONCILE_LOCK = asyncio.Lock()
    proxy_server.store_model_in_db = store_model_in_db
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = proxy_server
    try:
        yield
    finally:
        if saved is None:
            sys.modules.pop(PROXY_MODULE, None)
        else:
            sys.modules[PROXY_MODULE] = saved


def frozen(ids: list[str] | None) -> frozenset[str] | None:
    if ids is None:
        return None
    return frozenset(ids)


def error_report(raised: ProxyException) -> ErrorReport:
    return ErrorReport(
        message=raised.message,
        type=raised.type,
        param=raised.param,
        code=raised.code,
    )


def caller_role(caller: CallerInput) -> LitellmUserRoles:
    if caller["is_proxy_admin"]:
        return LitellmUserRoles.PROXY_ADMIN
    return LitellmUserRoles.INTERNAL_USER


async def answer(input_value: Input) -> Report:
    table = FakeModelTable(input_value.get("row"))
    router_ids = input_value.get("router_ids")
    router = FakeRouter([] if router_ids is None else router_ids)
    database = FakePrismaClient(FakeDatabase(table))
    outcome = ReconcileOutcome(
        still_desired=frozen(input_value["reload"]["still_desired"]),
        live_after=frozen(input_value["reload"]["live_after"]),
    )
    config = ReloadConfig(outcome=outcome)
    auth = UserAPIKeyAuth(
        user_role=caller_role(input_value["caller"]),
        user_id=input_value["caller"]["user_id"],
    )
    request = BlockModelRequest(model_id=input_value["model_id"])
    updated: LiteLLM_ProxyModelTable | None = None
    refusal: ErrorReport | None = None
    with fake_proxy(router, database, config, store_model_in_db=input_value["store_model_in_db"]):
        try:
            if input_value["action"] == "block":
                updated = await block_model(request, REQUEST, auth, None)
            else:
                updated = await unblock_model(request, REQUEST, auth, None)
        except ProxyException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
            refusal = error_report(raised)
    stored = row_report(table.row) if table.written else None
    return Report(row=row_report(updated), stored=stored, error=refusal)


def row_report(row: LiteLLM_ProxyModelTable | None) -> RowReport | None:
    if row is None:
        return None
    return RowReport(model_id=row.model_id, blocked=row.blocked, updated_by=row.updated_by)


def run(input_value: Input) -> Report:
    parsed = TypeAdapter(Input).validate_python(input_value)
    return asyncio.run(answer(parsed))
