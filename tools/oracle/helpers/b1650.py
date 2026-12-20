import copy
import json
import sys
import types
from collections.abc import Awaitable, Callable
from typing import Final, NotRequired, TypeAlias, TypedDict, TypeVar, overload

import litellm
from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.management_endpoints import cost_tracking_settings
from pydantic import JsonValue, TypeAdapter, ValidationError
from typing_extensions import override

litellm.suppress_debug_info = True
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
DISCOUNT_PATH: Final = "/config/cost_discount_config"
MARGIN_PATH: Final = "/config/cost_margin_config"
SWITCH_PATH: Final = "/config/block_requests_for_models_without_pricing"
DISCOUNT: Final = "cost_discount_config"
MARGIN: Final = "cost_margin_config"
SWITCH: Final = "block_requests_for_models_without_pricing"
RELOAD_FAILURE: Final = "the config could not be reloaded"
SAVE_FAILURE: Final = "the config could not be saved"
DATABASE_FAILURE: Final = "the config database is not reachable"


class Issue(TypedDict):
    type: str
    loc: list[str | int]
    msg: str


class Call(TypedDict):
    method: str
    path: str
    database_connected: bool
    store_model_in_db: bool
    block_unpriced: bool
    body: NotRequired[JsonValue]
    raw_body: NotRequired[str]
    content_type: NotRequired[str | None]
    reload_failure: NotRequired[str | None]
    save_failure: NotRequired[str | None]
    stored: NotRequired[dict[str, JsonValue]]


class Input(TypedDict):
    calls: list[Call]


class Answer(TypedDict):
    status: int
    body: dict[str, JsonValue]
    saved: list[dict[str, JsonValue]]
    published: dict[str, JsonValue]


JSON: Final = TypeAdapter(JsonValue)
OBJECT: Final = TypeAdapter(dict[str, JsonValue])
ISSUES: Final = TypeAdapter(list[Issue])
AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


class Config:
    def __init__(
        self,
        stored: dict[str, JsonValue],
        reload_failure: str | None,
        save_failure: str | None,
    ) -> None:
        self.stored = stored
        self.reload_failure = reload_failure
        self.save_failure = save_failure
        self.saved: list[dict[str, JsonValue]] = []

    async def get_config(self) -> dict[str, JsonValue]:
        if self.reload_failure is not None:
            raise RuntimeError(self.reload_failure)
        return copy.deepcopy(self.stored)

    async def save_config(self, *, new_config: dict[str, JsonValue]) -> None:
        if self.save_failure is not None:
            raise RuntimeError(self.save_failure)
        self.saved.append(copy.deepcopy(new_config))


# the database connection the routes only test for presence, since every config read is faked
class Database:
    pass


class ProxyServer(types.ModuleType):
    prisma_client: Database | None
    proxy_config: Config
    store_model_in_db: bool
    master_key: str | None

    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client = None
        self.proxy_config = Config({}, None, None)
        self.store_model_in_db = False
        self.master_key = None


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


# the lookup FastAPI makes for the key check, answered for every callback the routes declare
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


# the cost settings routes with a signed-in master caller in place of the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self) -> None:
        super().__init__()
        self.dependency_overrides = Overrides(self.answer)
        self.include_router(cost_tracking_settings.router)

    def answer(self) -> UserAPIKeyAuth:
        return UserAPIKeyAuth()


def install(call: Call) -> None:
    stored = call.get("stored")
    PROXY.proxy_config = Config(
        copy.deepcopy({} if stored is None else stored),
        call.get("reload_failure"),
        call.get("save_failure"),
    )
    PROXY.prisma_client = Database() if call["database_connected"] else None
    PROXY.store_model_in_db = call["store_model_in_db"]
    litellm.cost_discount_config = {}
    litellm.cost_margin_config = {}
    litellm.block_requests_for_models_without_pricing = call["block_unpriced"]


def request_payload(call: Call) -> bytes | None:
    if "raw_body" in call:
        return call["raw_body"].encode()
    if "body" in call:
        return json.dumps(call["body"]).encode()
    return None


def request_headers(call: Call) -> dict[str, str]:
    content_type = call.get("content_type")
    if content_type is None:
        return {}
    return {"content-type": content_type}


def setting_key(path: str) -> str:
    if path == DISCOUNT_PATH:
        return DISCOUNT
    if path == MARGIN_PATH:
        return MARGIN
    if path == SWITCH_PATH:
        return SWITCH
    raise ValueError(f"unknown path: {path}")


def runtime_value(key: str) -> JsonValue:
    if key == DISCOUNT:
        return JSON.validate_python(litellm.cost_discount_config)
    if key == MARGIN:
        return JSON.validate_python(litellm.cost_margin_config)
    return JSON.validate_python(bool(litellm.block_requests_for_models_without_pricing))


def project(body: dict[str, JsonValue]) -> dict[str, JsonValue]:
    try:
        issues = ISSUES.validate_python(body.get("detail"))
    except ValidationError:
        return body
    body["detail"] = JSON.validate_python(issues)
    return body


def answer_for(call: Call) -> Answer:
    install(call)
    key = setting_key(call["path"])
    response = TestClient(App(), raise_server_exceptions=False).request(
        call["method"],
        call["path"],
        content=request_payload(call),
        headers=request_headers(call),
    )
    config = PROXY.proxy_config
    return {
        "status": response.status_code,
        "body": project(OBJECT.validate_json(response.content)),
        "saved": config.saved,
        "published": {key: runtime_value(key)},
    }


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
