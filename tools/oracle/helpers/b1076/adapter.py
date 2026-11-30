import sys
import types
from typing import Final

import litellm
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_request_processing import open_sse_before_first_byte as open_sse
from litellm.proxy.common_request_processing import ttft_keepalive_interval as keepalive_interval
from litellm.vector_stores.vector_store_registry import VectorStoreRegistry
from pydantic import JsonValue

from .wire import (
    OPTIONAL_FLOAT,
    OPTIONAL_INT,
    OPTIONAL_TEXT,
    PICTURE,
    PROCESSING_MODULE,
    PROXY_MODULE,
    TEXT,
    Call,
    Processed,
    Settings,
)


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
    SCRIPT.reply = call.get("reply")
    scripted = call.get("reply_headers")
    SCRIPT.headers = [] if scripted is None else scripted
    PROCESSED.clear()
