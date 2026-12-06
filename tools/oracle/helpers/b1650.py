import copy
import json
import sys
import types
from typing import Final, NotRequired, TypedDict

import litellm
from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.management_endpoints import cost_tracking_settings
from pydantic import JsonValue, TypeAdapter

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


class ProxyServer(types.ModuleType):
    prisma_client: object | None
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


def authorized_caller() -> UserAPIKeyAuth:
    return UserAPIKeyAuth()


def app() -> FastAPI:
    application = FastAPI()
    application.dependency_overrides[cost_tracking_settings.user_api_key_auth] = authorized_caller
    application.include_router(cost_tracking_settings.router)
    return application


def install(call: Call) -> None:
    stored = call.get("stored")
    PROXY.proxy_config = Config(
        copy.deepcopy({} if stored is None else stored),
        call.get("reload_failure"),
        call.get("save_failure"),
    )
    PROXY.prisma_client = object() if call["database_connected"] else None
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
    detail = body.get("detail")
    if not isinstance(detail, list):
        return body
    body["detail"] = JSON.validate_python(ISSUES.validate_python(detail))
    return body


def answer_for(call: Call) -> Answer:
    install(call)
    key = setting_key(call["path"])
    response = TestClient(app(), raise_server_exceptions=False).request(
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
