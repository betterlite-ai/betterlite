import sys
import types
from collections.abc import Awaitable, Callable
from typing import Final, Literal, Required, TypeAlias, TypedDict, TypeVar, overload

import litellm
from fastapi import FastAPI, Request, Response
from fastapi.testclient import TestClient
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_request_processing import open_sse_before_first_byte as open_sse
from litellm.proxy.common_request_processing import ttft_keepalive_interval as keepalive_interval
from litellm.vector_stores.vector_store_registry import VectorStoreRegistry
from pydantic import ConfigDict, JsonValue, TypeAdapter
from typing_extensions import override

JSON: Final = TypeAdapter(JsonValue)
TEXT: Final = TypeAdapter(str)
OPTIONAL_TEXT: Final = TypeAdapter(str | None)
OPTIONAL_FLOAT: Final = TypeAdapter(float | None)
OPTIONAL_INT: Final = TypeAdapter(int | None)
PICTURE: Final = TypeAdapter(Response, config=ConfigDict(arbitrary_types_allowed=True))
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
PROCESSING_MODULE: Final = "litellm.proxy.common_request_processing"
LIST_PATH: Final = "/vector_store/list"
SKIPPED: Final = {"content-length", "date", "server"}

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


class Caller(TypedDict):
    metadata: dict[str, JsonValue]


class Call(TypedDict, total=False):
    route: Required[Literal["list", "retrieve", "content"]]
    vector_store_id: Required[str]
    file_id: str
    query: str
    alias: bool
    headers: list[tuple[str, str]]
    body: JsonValue
    registry: list[dict[str, JsonValue]] | None
    require_managed_files: bool
    caller: Caller
    reply: JsonValue
    reply_headers: list[tuple[str, str]]


class Input(TypedDict):
    calls: list[Call]


class Settings(TypedDict):
    user_model: str | None
    user_temperature: float | None
    user_request_timeout: float | None
    user_max_tokens: int | None
    user_api_base: str | None
    version: str | None


class Processed(TypedDict):
    data: dict[str, JsonValue]
    route_type: str
    model: str | None
    settings: Settings


class Answer(TypedDict):
    status: int
    body: JsonValue
    headers: dict[str, str]
    processed: list[Processed]


# the managed vector stores table the list route reads to fill the proxy's registry
class StoreTable:
    def __init__(self, rows: list[dict[str, JsonValue]]) -> None:
        self.rows = rows

    async def find_many(self, *, order: dict[str, str]) -> list[dict[str, JsonValue]]:
        del order
        return self.rows


class FakeDb:
    def __init__(self, table: StoreTable) -> None:
        self.table = table

    def __getattr__(self, name: str) -> StoreTable:
        del name
        return self.table


# the proxy's database: every table lookup answers the call's vector store rows
class FakePrisma:
    def __init__(self, rows: list[dict[str, JsonValue]]) -> None:
        self.db = FakeDb(StoreTable(rows))


class Script:
    def __init__(self) -> None:
        self.reply: JsonValue = None
        self.headers: list[tuple[str, str]] = []


class FakeLogging(types.SimpleNamespace):
    def get_proxy_hook(self, _name: str) -> JsonValue:
        return None


class ProxyServer(types.ModuleType):
    general_settings: dict[str, JsonValue]
    llm_router: JsonValue
    proxy_config: JsonValue
    proxy_logging_obj: FakeLogging
    select_data_generator: JsonValue
    user_model: str | None
    user_temperature: float | None
    user_request_timeout: float | None
    user_max_tokens: int | None
    user_api_base: str | None
    version: str | None
    prisma_client: FakePrisma | None
    user_api_key_cache: JsonValue

    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.general_settings = {}
        self.llm_router = None
        self.proxy_config = None
        self.proxy_logging_obj = FakeLogging()
        self.select_data_generator = None
        self.user_model = None
        self.user_temperature = None
        self.user_request_timeout = None
        self.user_max_tokens = None
        self.user_api_base = None
        self.version = None
        self.prisma_client = None
        self.user_api_key_cache = None


SCRIPT: Final = Script()
PROCESSED: Final[list[Processed]] = []
PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


class FakeProcessor:
    def __init__(self, data: dict[str, JsonValue]) -> None:
        self.data = data

    async def base_process_llm_request(self, **kwargs: JsonValue) -> JsonValue:
        settings: Settings = {
            "user_model": OPTIONAL_TEXT.validate_python(kwargs["user_model"]),
            "user_temperature": OPTIONAL_FLOAT.validate_python(kwargs["user_temperature"]),
            "user_request_timeout": OPTIONAL_FLOAT.validate_python(kwargs["user_request_timeout"]),
            "user_max_tokens": OPTIONAL_INT.validate_python(kwargs["user_max_tokens"]),
            "user_api_base": OPTIONAL_TEXT.validate_python(kwargs["user_api_base"]),
            "version": OPTIONAL_TEXT.validate_python(kwargs["version"]),
        }
        PROCESSED.append(
            {
                "data": dict(self.data),
                "route_type": TEXT.validate_python(kwargs["route_type"]),
                "model": OPTIONAL_TEXT.validate_python(kwargs["model"]),
                "settings": settings,
            }
        )
        fastapi_response = PICTURE.validate_python(kwargs["fastapi_response"])
        for name, value in SCRIPT.headers:
            fastapi_response.headers[name] = value
        return SCRIPT.reply


class ProcessingModule(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.ProxyBaseLLMRequestProcessing = FakeProcessor
        self.open_sse_before_first_byte = open_sse
        self.ttft_keepalive_interval = keepalive_interval


PROCESSING: Final = ProcessingModule(PROCESSING_MODULE)
sys.modules[PROCESSING_MODULE] = PROCESSING


class Auth:
    def __init__(self) -> None:
        self.caller = UserAPIKeyAuth(user_id="oracle")

    def answer(self) -> UserAPIKeyAuth:
        caller = self.caller
        return caller


AUTH: Final = Auth()


# the key check every route declares, answered without knowing which callback was asked for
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


# the vector store routes with the call's caller standing in for the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, answer: AuthAnswer) -> None:
        super().__init__()
        from litellm.proxy.vector_store_endpoints import management_endpoints
        from litellm.proxy.vector_store_files_endpoints import endpoints

        self.answer: AuthAnswer = answer
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(endpoints.router)
        self.include_router(management_endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.answer()


def caller_of(call: Call) -> UserAPIKeyAuth:
    caller = call.get("caller")
    metadata = None if caller is None else caller.get("metadata")
    if metadata is None:
        return UserAPIKeyAuth(user_id="oracle")
    return UserAPIKeyAuth(user_id="oracle", metadata=metadata)


def install(call: Call) -> None:
    registry = call.get("registry")
    litellm.require_managed_files = call.get("require_managed_files") is True
    litellm.vector_store_registry = None if registry is None else VectorStoreRegistry()
    PROXY.general_settings = {}
    PROXY.llm_router = None
    PROXY.proxy_config = None
    PROXY.proxy_logging_obj = FakeLogging()
    PROXY.select_data_generator = None
    PROXY.user_model = "settings-model"
    PROXY.user_temperature = 0.25
    PROXY.user_request_timeout = 30.0
    PROXY.user_max_tokens = 64
    PROXY.user_api_base = "https://settings.test"
    PROXY.version = "1.105.1"
    PROXY.prisma_client = None if registry is None else FakePrisma(registry)
    PROXY.user_api_key_cache = None
    AUTH.caller = caller_of(call)
    SCRIPT.reply = call.get("reply")
    scripted = call.get("reply_headers")
    SCRIPT.headers = [] if scripted is None else scripted
    PROCESSED.clear()


def url_for(call: Call) -> str:
    prefix = "/v1" if call.get("alias") is True else ""
    store = call["vector_store_id"]
    file_id = call.get("file_id", "")
    route = call["route"]
    if route == "list":
        return with_query(f"{prefix}/vector_stores/{store}/files", call.get("query"))
    if route == "retrieve":
        return with_query(f"{prefix}/vector_stores/{store}/files/{file_id}", call.get("query"))
    return with_query(f"{prefix}/vector_stores/{store}/files/{file_id}/content", call.get("query"))


def with_query(path: str, query: str | None) -> str:
    if not query:
        return path
    return f"{path}?{query}"


def filtered_headers(headers: dict[str, str]) -> dict[str, str]:
    filtered: dict[str, str] = {}
    for name, value in headers.items():
        if name.lower() in SKIPPED:
            continue
        filtered[name] = value
    return filtered


def answer_for(call: Call) -> Answer:
    install(call)
    pairs = call.get("headers")
    headers = {} if pairs is None else dict(pairs)
    client = TestClient(App(AUTH.answer), raise_server_exceptions=False)
    registry = call.get("registry")
    if registry is not None:
        client.request("GET", LIST_PATH)
    response = client.request("GET", url_for(call), headers=headers, json=call.get("body"))
    answer: Answer = {
        "status": response.status_code,
        "body": JSON.validate_json(response.content),
        "headers": filtered_headers(dict(response.headers)),
        "processed": list(PROCESSED),
    }
    return answer


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
