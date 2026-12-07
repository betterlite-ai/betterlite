import asyncio
import logging
import sys
from collections.abc import Awaitable, Callable, Generator, Mapping
from contextlib import contextmanager
from types import ModuleType
from typing import Final, NotRequired, TypedDict, cast

from litellm.models.model import LiteLLM_ProxyModelTable
from litellm.proxy._types import (
    LitellmUserRoles,
    ProxyException,
    ReconcileOutcome,
    UserAPIKeyAuth,
)
from litellm.proxy.auth.litellm_license import LicenseCheck
from litellm.proxy.management_endpoints.model_management_endpoints import add_new_model
from litellm.types.router import Deployment
from pydantic import JsonValue, TypeAdapter

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
HELPER_LOGGER: Final = logging.getLogger("betterlite.oracle.b1215")
HELPER_LOGGER.addHandler(logging.NullHandler())
HELPER_LOGGER.propagate = False


class Input(TypedDict):
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: NotRequired[dict[str, JsonValue] | None]
    written_live: bool


class RequestBody(TypedDict):
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: NotRequired[dict[str, JsonValue]]


class ApiKeyParams(TypedDict, total=False):
    api_key: str


class StoredData(TypedDict):
    model_id: str
    model_name: str
    litellm_params: str
    model_info: str
    created_by: str
    updated_by: str


class StoredRow(TypedDict):
    model_id: str
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: dict[str, JsonValue]


class RowReport(TypedDict):
    model_name: str
    model_info: dict[str, JsonValue]
    api_key_encrypted: bool | None


class ErrorReport(TypedDict):
    type: str
    param: str | None
    code: str
    saved_to_database: bool
    not_live: bool


class Report(TypedDict):
    row: RowReport | None
    stored: RowReport | None
    error: ErrorReport | None


AddModelCall = Callable[
    [Deployment, UserAPIKeyAuth], Awaitable[LiteLLM_ProxyModelTable | None]
]
ADD_MODEL: Final[AddModelCall] = cast(AddModelCall, add_new_model)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L2357
API_KEY_PARAMS: Final = TypeAdapter(ApiKeyParams)
JSON_OBJECT: Final = TypeAdapter(dict[str, JsonValue])
STORED_DATA: Final = TypeAdapter(StoredData)


class FakeModelTable:
    row: LiteLLM_ProxyModelTable | None
    record: StoredRow | None

    def __init__(self) -> None:
        self.row = None
        self.record = None

    async def create(self, *, data: Mapping[str, str]) -> LiteLLM_ProxyModelTable:
        parsed = STORED_DATA.validate_python(data)
        params = JSON_OBJECT.validate_json(parsed["litellm_params"])
        info = JSON_OBJECT.validate_json(parsed["model_info"])
        self.record = StoredRow(
            model_id=parsed["model_id"],
            model_name=parsed["model_name"],
            litellm_params=params,
            model_info=info,
        )
        created = LiteLLM_ProxyModelTable(
            model_id=parsed["model_id"],
            model_name=parsed["model_name"],
            litellm_params=params,
            model_info=info,
            created_by=parsed["created_by"],
            updated_by=parsed["updated_by"],
        )
        self.row = created
        return created


class FakeDatabase:
    litellm_proxymodeltable: FakeModelTable

    def __init__(self, table: FakeModelTable) -> None:
        self.litellm_proxymodeltable = table


class FakePrismaClient:
    db: FakeDatabase

    def __init__(self, database: FakeDatabase) -> None:
        self.db = database


class UnlicensedCheck(LicenseCheck):
    def __init__(self) -> None:
        self.airgapped_license_data = None


class ReloadConfig:
    table: FakeModelTable
    written_live: bool

    def __init__(self, table: FakeModelTable, *, written_live: bool) -> None:
        self.table = table
        self.written_live = written_live

    async def add_deployment(
        self, *, prisma_client: FakePrismaClient, proxy_logging_obj: logging.Logger
    ) -> ReconcileOutcome:
        del prisma_client, proxy_logging_obj
        record = self.table.record
        desired: frozenset[str] = (
            frozenset() if record is None else frozenset([record["model_id"]])
        )
        return ReconcileOutcome(
            still_desired=desired,
            live_after=desired if self.written_live else frozenset(),
        )


class ProxyServer(ModuleType):
    llm_router: None = None
    prisma_client: FakePrismaClient | None = None
    proxy_config: ReloadConfig | None = None
    proxy_logging_obj: logging.Logger | None = None
    verbose_proxy_logger: logging.Logger | None = None
    general_settings: dict[str, JsonValue]
    master_key: str | None = None
    store_model_in_db: bool = False
    premium_user: bool = False
    redis_usage_cache: None = None
    _license_check: LicenseCheck = UnlicensedCheck()
    heuristic_v1_tuning_baselines: dict[str, str] | None = None


@contextmanager
def fake_proxy(
    database: FakePrismaClient, reload: ReloadConfig
) -> Generator[None]:
    proxy_server = ProxyServer(PROXY_MODULE)
    proxy_server.prisma_client = database
    proxy_server.proxy_config = reload
    proxy_server.proxy_logging_obj = HELPER_LOGGER
    proxy_server.verbose_proxy_logger = HELPER_LOGGER
    proxy_server.general_settings = {}
    proxy_server.master_key = "sk-oracle-b1215"
    proxy_server.store_model_in_db = True
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = proxy_server
    try:
        yield
    finally:
        if saved is None:
            sys.modules.pop(PROXY_MODULE, None)
        else:
            sys.modules[PROXY_MODULE] = saved


def request_body(input_value: Input) -> RequestBody:
    body = RequestBody(
        model_name=input_value["model_name"],
        litellm_params=input_value["litellm_params"],
    )
    model_info = input_value.get("model_info")
    if model_info is not None:
        body["model_info"] = model_info
    return body


def model_info_report(info: dict[str, JsonValue]) -> dict[str, JsonValue]:
    return {key: value for key, value in info.items() if key != "id"}


def row_report(record: StoredRow | None, sent: ApiKeyParams) -> RowReport | None:
    if record is None:
        return None
    stored_params = API_KEY_PARAMS.validate_python(record["litellm_params"])
    sent_key = sent.get("api_key")
    stored_key = stored_params.get("api_key")
    encrypted: bool | None = None
    if sent_key is not None:
        encrypted = stored_key is not None and stored_key != sent_key
    return RowReport(
        model_name=record["model_name"],
        model_info=model_info_report(record["model_info"]),
        api_key_encrypted=encrypted,
    )


def error_report(raised: ProxyException) -> ErrorReport:
    return ErrorReport(
        type=raised.type,
        param=raised.param,
        code=raised.code,
        saved_to_database="was saved to the database" in raised.message,
        not_live="are not live in this pod's router" in raised.message,
    )


async def answer(input_value: Input) -> Report:
    table = FakeModelTable()
    database = FakePrismaClient(FakeDatabase(table))
    config = ReloadConfig(table, written_live=input_value["written_live"])
    deployment = Deployment.model_validate(request_body(input_value))  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/router.py#L647
    auth = UserAPIKeyAuth(
        user_role=LitellmUserRoles.PROXY_ADMIN,
        user_id="oracle-admin",
    )
    sent = API_KEY_PARAMS.validate_python(input_value["litellm_params"])
    refusal: ErrorReport | None = None
    completed = False
    with fake_proxy(database, config):
        try:
            await ADD_MODEL(deployment, auth)
            completed = True
        except ProxyException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
            refusal = error_report(raised)
    stored = row_report(table.record, sent)
    return Report(
        row=stored if completed else None,
        stored=stored,
        error=refusal,
    )


def run(input_value: Input) -> Report:
    parsed = TypeAdapter(Input).validate_python(input_value)
    return asyncio.run(answer(parsed))
