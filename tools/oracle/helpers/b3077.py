import json
import sys
import types
from collections.abc import Awaitable, Callable
from typing import Final, Literal, TypeAlias, TypedDict, TypeVar, overload

import litellm
from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.integrations.vantage.vantage_logger import VantageLogger
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.common_utils.encrypt_decrypt_utils import encrypt_value_helper
from litellm.proxy.spend_tracking.vantage_endpoints import router
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

SETTINGS_PATH: Final = "/vantage/settings"
INIT_PATH: Final = "/vantage/init"
DELETE_PATH: Final = "/vantage/delete"
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
JSON_HEADERS: Final = {"content-type": "application/json"}
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


class Caller(TypedDict):
    user_id: str
    user_role: str
    team_id: str | None


class SettingsRow(TypedDict):
    api_key: str | None
    integration_token: str | None
    base_url: str | None


class RouteCall(TypedDict):
    route: Literal["get", "update", "init", "delete"]
    caller: Caller
    database: bool
    settings: SettingsRow | None
    body: str | None
    registered: bool


class Input(TypedDict):
    calls: list[RouteCall]


class AnswerBody(TypedDict):
    status: int
    body: JsonValue


class Answer(TypedDict):
    status: int
    body: JsonValue
    after: AnswerBody | None
    callbacks: bool


class ConfigRow:
    def __init__(self, param_value: str) -> None:
        self.param_value = param_value


class ConfigTable:
    def __init__(self, row: ConfigRow | None) -> None:
        self.row = row

    async def find_first(self, *, where: dict[str, str]) -> ConfigRow | None:
        del where
        return self.row

    async def upsert(
        self, *, where: dict[str, str], data: dict[str, dict[str, str]]
    ) -> ConfigRow:
        del where
        created = data["create"]
        self.row = ConfigRow(created["param_value"])
        return self.row

    async def delete(self, *, where: dict[str, str]) -> ConfigRow | None:
        del where
        row = self.row
        self.row = None
        return row


class FakeDb:
    def __init__(self, table: ConfigTable) -> None:
        self.litellm_config = table


class FakePrisma:
    def __init__(self, table: ConfigTable) -> None:
        self.db = FakeDb(table)


class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None
        self.master_key: str | None = None
        self.general_settings: dict[str, JsonValue] = {}


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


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


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def caller_of(caller: Caller) -> UserAPIKeyAuth:
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=LitellmUserRoles(caller["user_role"]),
        team_id=caller["team_id"],
    )


def admin_caller() -> UserAPIKeyAuth:
    return caller_of(
        {"user_id": "after", "user_role": "proxy_admin", "team_id": None}
    )


def stored_json(row: SettingsRow) -> str:
    values: dict[str, JsonValue] = {}
    api_key = row["api_key"]
    if api_key is not None:
        values["api_key"] = encrypt_value_helper(api_key)
    integration_token = row["integration_token"]
    if integration_token is not None:
        values["integration_token"] = encrypt_value_helper(integration_token)
    base_url = row["base_url"]
    if base_url is not None:
        values["base_url"] = base_url
    return json.dumps(values)


def table_for(row: SettingsRow | None) -> ConfigTable:
    if row is None:
        return ConfigTable(None)
    return ConfigTable(ConfigRow(stored_json(row)))


def prepare_loggers(registered: bool) -> None:
    if registered:
        litellm.callbacks = [
            VantageLogger(
                api_key="oracle-key-123456789",
                integration_token="oracle-token-123456789",
                base_url="https://api.vantage.sh",
            )
        ]
        return
    litellm.callbacks = []


def callbacks_registered() -> bool:
    return bool(
        litellm.logging_callback_manager.get_custom_loggers_for_type(
            callback_type=VantageLogger
        )
    )


def request_of(call: RouteCall) -> tuple[str, str, bytes | None]:
    route = call["route"]
    if route == "get":
        return "GET", SETTINGS_PATH, None
    if route == "delete":
        return "DELETE", DELETE_PATH, None
    body = call["body"]
    if body is None:
        return "PUT", SETTINGS_PATH, b""
    if route == "update":
        return "PUT", SETTINGS_PATH, body.encode()
    return "POST", INIT_PATH, body.encode()


def ask(caller: UserAPIKeyAuth, method: str, url: str, content: bytes | None) -> AnswerBody:
    client = TestClient(App(caller), raise_server_exceptions=False)
    response = client.request(method, url, content=content, headers=JSON_HEADERS)
    return {"status": response.status_code, "body": BODY.validate_json(response.content)}


def after_answer() -> AnswerBody:
    return ask(admin_caller(), "GET", SETTINGS_PATH, None)


def answer_for(call: RouteCall) -> Answer:
    prepare_loggers(call["registered"])
    PROXY.prisma_client = FakePrisma(table_for(call["settings"])) if call["database"] else None
    method, url, content = request_of(call)
    reply = ask(caller_of(call["caller"]), method, url, content)
    after = after_answer() if call["database"] else None
    return {
        "status": reply["status"],
        "body": reply["body"],
        "after": after,
        "callbacks": callbacks_registered(),
    }


def run(input_value: Input) -> list[Answer]:
    return [answer_for(call) for call in input_value["calls"]]
