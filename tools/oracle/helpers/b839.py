import sys
import types
from collections.abc import Generator
from contextlib import contextmanager
from typing import Final, Literal, TypedDict

from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.management_endpoints.model_management_endpoints import router
from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired

PUBLIC_GROUPS_PATH: Final = "/model_group/make_public"
USEFUL_LINKS_PATH: Final = "/model_hub/update_useful_links"
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Caller(TypedDict):
    user_role: str | None
    user_id: str | None


class PublicGroupsCall(TypedDict):
    route: Literal["public_groups"]
    caller: Caller
    store_model_in_db: bool
    stored: NotRequired[JsonValue]
    model_groups: list[str]


class UsefulLinksCall(TypedDict):
    route: Literal["useful_links"]
    caller: Caller
    store_model_in_db: bool
    stored: NotRequired[JsonValue]
    useful_links: dict[str, JsonValue]


class Input(TypedDict):
    calls: list[PublicGroupsCall | UsefulLinksCall]


class Answer(TypedDict):
    status: int
    body: JsonValue
    stored: JsonValue


# LiteLLM's save_config between requests: the section it reads back and the one its last save wrote
class FakeProxyConfig:
    def __init__(self) -> None:
        self.stored: JsonValue = None

    async def get_config(self) -> dict[str, JsonValue]:
        if self.stored is None:
            return {}
        return {"litellm_settings": self.stored}

    async def save_config(self, new_config: dict[str, JsonValue]) -> None:
        self.stored = new_config.get("litellm_settings")


# the proxy module the endpoints import their config and flag from inside the request
class ProxyServer(types.ModuleType):
    proxy_config: FakeProxyConfig
    store_model_in_db: bool


@contextmanager
def fake_proxy(config: FakeProxyConfig, store_model_in_db: bool) -> Generator[None]:
    proxy_server = ProxyServer(PROXY_MODULE)
    proxy_server.proxy_config = config
    proxy_server.store_model_in_db = store_model_in_db
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = proxy_server
    try:
        yield
    finally:
        if saved is None:
            del sys.modules[PROXY_MODULE]
        else:
            sys.modules[PROXY_MODULE] = saved


# the caller the key check returns, standing in for the route's dependency
class AnswerCaller:
    def __init__(self, caller: UserAPIKeyAuth) -> None:
        self.caller = caller

    def __call__(self) -> UserAPIKeyAuth:
        return self.caller


def caller_of(caller: Caller) -> UserAPIKeyAuth:
    role = None if caller["user_role"] is None else LitellmUserRoles(caller["user_role"])
    return UserAPIKeyAuth(user_id=caller["user_id"], user_role=role)


def ask(
    caller: UserAPIKeyAuth,
    path: str,
    payload: dict[str, JsonValue],
) -> tuple[int, JsonValue]:
    app = FastAPI()
    app.dependency_overrides[user_api_key_auth] = AnswerCaller(caller)
    app.include_router(router)
    client = TestClient(app, raise_server_exceptions=False)
    response = client.request("POST", path, json=payload)
    return response.status_code, BODY.validate_json(response.content)


def answer_for(
    call: PublicGroupsCall | UsefulLinksCall,
    config: FakeProxyConfig,
) -> Answer:
    stored = call.get("stored")
    if stored is not None:
        config.stored = stored
    caller = caller_of(call["caller"])
    with fake_proxy(config, call["store_model_in_db"]):
        if call["route"] == "public_groups":
            groups: list[JsonValue] = [group for group in call["model_groups"]]
            status, body = ask(caller, PUBLIC_GROUPS_PATH, {"model_groups": groups})
        else:
            status, body = ask(
                caller, USEFUL_LINKS_PATH, {"useful_links": call["useful_links"]}
            )
    return {"status": status, "body": body, "stored": config.stored}


def run(input_value: Input) -> list[Answer]:
    config = FakeProxyConfig()
    return [answer_for(call, config) for call in input_value["calls"]]
