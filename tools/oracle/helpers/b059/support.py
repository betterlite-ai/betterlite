import sys
from collections.abc import Mapping
from types import ModuleType
from typing import Final, TypedDict, Unpack

from litellm.models.end_user import LiteLLM_EndUserTable
from litellm.proxy._types import LitellmUserRoles, ProxyException, UserAPIKeyAuth
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints import customer_endpoints
from litellm.proxy.utils import PrismaClient
from litellm.types.proxy.management_endpoints import common_daily_activity as activity_types
from pydantic import BaseModel, Field, JsonValue, TypeAdapter
from typing_extensions import override

JSON: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
CALLER_ID: Final = "oracle-caller"
DEFAULT_PAGE: Final = 1
DEFAULT_PAGE_SIZE: Final = 10


class RowInput(TypedDict):
    user_id: str
    blocked: bool
    alias: str | None


class InfoStep(TypedDict):
    database: bool
    end_user_id: str


class ListStep(TypedDict):
    database: bool
    role: str | None


class ActivityStep(TypedDict):
    database: bool
    role: str | None
    end_user_ids: str | None
    exclude_end_user_ids: str | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    page: int | None
    page_size: int | None


class Input(TypedDict):
    rows: list[RowInput]
    info: list[InfoStep]
    list_steps: list[ListStep]
    activity: list[ActivityStep]


class ActivityCall(TypedDict):
    prisma_client: PrismaClient
    table_name: str
    entity_id_field: str
    entity_id: list[str] | None
    entity_metadata_field: Mapping[str, Mapping[str, JsonValue]] | None
    exclude_entity_ids: list[str] | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    page: int
    page_size: int


class InFilter(BaseModel):
    ids: list[str] = Field(alias="in")


class RouteView(BaseModel):
    path: str
    methods: set[str] | None = None
    include_in_schema: bool = True


IN_FILTER: TypeAdapter[InFilter] = TypeAdapter(InFilter)
ROUTE_VIEW: TypeAdapter[RouteView] = TypeAdapter(RouteView)


class Board:
    def __init__(self) -> None:
        self.events: list[str] = []


class EndUserTable:
    def __init__(self, board: Board, rows: list[LiteLLM_EndUserTable]) -> None:
        self.board = board
        self.rows = rows

    async def find_first(
        self, where: Mapping[str, str], include: Mapping[str, bool]
    ) -> LiteLLM_EndUserTable | None:
        del include
        wanted = where["user_id"]
        for row in self.rows:
            if row.user_id == wanted:
                return row
        return None

    async def find_many(
        self,
        where: Mapping[str, InFilter] | None = None,
        include: Mapping[str, bool] | None = None,
    ) -> list[LiteLLM_EndUserTable]:
        del include
        if where is None:
            return list(self.rows)
        raw = where.get("user_id")
        if raw is None:
            self.board.events.append("find_many all")
            return list(self.rows)
        found = IN_FILTER.validate_python(raw)
        self.board.events.append(f"find_many_in {','.join(found.ids)}")
        wanted = set(found.ids)
        return [row for row in self.rows if row.user_id in wanted]


class FakeDb(PrismaWrapper):
    def __init__(self, board: Board, rows: list[LiteLLM_EndUserTable]) -> None:
        self.tables: dict[str, EndUserTable] = {
            "litellm_endusertable": EndUserTable(board, rows)
        }

    @override
    def __getattr__(self, name: str) -> EndUserTable:
        table = self.tables.get(name)
        if table is None:
            raise AttributeError(name)
        return table


class FakePrismaClient(PrismaClient):
    def __init__(self, board: Board, rows: list[LiteLLM_EndUserTable]) -> None:
        self.db = FakeDb(board, rows)


class ProxyServer(ModuleType):
    prisma_client: PrismaClient | None = None


class Recorder:
    def __init__(self) -> None:
        self.calls: list[ActivityCall] = []

    async def __call__(
        self, **kwargs: Unpack[ActivityCall]
    ) -> activity_types.SpendAnalyticsPaginatedResponse:
        self.calls.append(kwargs)
        return activity_types.SpendAnalyticsPaginatedResponse(results=[])

    def latest(self) -> ActivityCall | None:
        if not self.calls:
            return None
        return self.calls[-1]


def install_proxy(prisma_client: PrismaClient | None) -> ModuleType | None:
    module = ProxyServer(PROXY_MODULE)
    module.prisma_client = prisma_client
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = module
    return saved


def restore_proxy(saved: ModuleType | None) -> None:
    if saved is None:
        del sys.modules[PROXY_MODULE]
        return
    sys.modules[PROXY_MODULE] = saved


def caller_for(role: str | None) -> UserAPIKeyAuth:
    user_role = None if role is None else LitellmUserRoles(role)
    return UserAPIKeyAuth(user_id=CALLER_ID, user_role=user_role)


def proxy_status(error: ProxyException) -> int:
    code = error.code
    if code == "None":
        return 500
    return int(code)


def metadata_view(fields: Mapping[str, Mapping[str, JsonValue]] | None) -> JsonValue:
    if fields is None:
        return None
    converted: dict[str, JsonValue] = {}
    for end_user_id, values in fields.items():
        converted[end_user_id] = JSON.validate_python(dict(values))  # type: ignore[misc]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/customer_endpoints.py#L511
    return converted


def call_view(call: ActivityCall) -> JsonValue:
    entity_id: list[JsonValue] | None = None
    given_ids = call["entity_id"]
    if given_ids is not None:
        entity_id = list[JsonValue](given_ids)
    exclude: list[JsonValue] | None = None
    given_exclude = call["exclude_entity_ids"]
    if given_exclude is not None:
        exclude = list[JsonValue](given_exclude)
    payload: dict[str, JsonValue] = {
        "table_name": call["table_name"],
        "entity_id_field": call["entity_id_field"],
        "entity_id": entity_id,
        "entity_metadata_field": metadata_view(call["entity_metadata_field"]),
        "exclude_entity_ids": exclude,
        "start_date": call["start_date"],
        "end_date": call["end_date"],
        "model": call["model"],
        "api_key": call["api_key"],
        "page": call["page"],
        "page_size": call["page_size"],
    }
    return JSON.validate_python(payload)


def routes_view() -> JsonValue:
    documented: dict[str, bool] = {}
    for route in customer_endpoints.router.routes:
        view = ROUTE_VIEW.validate_python(route, from_attributes=True)
        if view.methods is not None and "GET" in view.methods:
            documented[view.path] = view.include_in_schema
    entries: list[JsonValue] = [
        {"path": path, "documented": documented[path]} for path in sorted(documented)
    ]
    return entries
