import asyncio
import os
import re
import sys
import types
from collections.abc import Awaitable, Callable, Coroutine
from http import HTTPStatus
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Final, Literal, Protocol, TypeAlias, TypedDict, TypeVar, overload

import litellm
from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from httpx2 import Response
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.ui_crud_endpoints import proxy_setting_endpoints
from litellm.proxy.ui_crud_endpoints.proxy_setting_endpoints import router
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

litellm.suppress_debug_info = True

GET_PATH: Final = "/get/ui_theme_settings"
UPDATE_PATH: Final = "/update/ui_theme_settings"
UPLOAD_PATH: Final = "/upload/logo"
PROXY_MODULE: Final = "litellm.proxy.proxy_server"
ENVIRONMENT_NAMES: Final[tuple[str, str, str]] = (
    "UI_LOGO_PATH",
    "UI_LOGO_PATH_DARK",
    "LITELLM_FAVICON_URL",
)
UPLOADS_PREFIX: Final = "<uploads>"
GENERATED_NAME: Final[re.Pattern[str]] = re.compile(r"logo_[0-9a-f]{32}")
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
JSON_OBJECT: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
NUMBER: Final[TypeAdapter[int]] = TypeAdapter(int)

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]


class AuditCall(Protocol):
    def __call__(
        self, user_api_key_dict: UserAPIKeyAuth, **kwargs: JsonValue
    ) -> Coroutine[None, None, None]: ...


_Default = TypeVar("_Default")


class Input(TypedDict):
    operation: Literal["get", "update", "upload"]
    config: dict[str, JsonValue]
    environment: dict[str, str]
    store_model_in_db: bool
    role: str
    body: dict[str, JsonValue]
    filename: str
    content_size: int
    content_byte: int


class Audit(TypedDict):
    before: JsonValue
    after: JsonValue
    user_id: str | None


class Upload(TypedDict):
    filename: str
    file_path: str
    file_size: int
    written: int


class Answer(TypedDict):
    status: int
    body: JsonValue
    environment: dict[str, str | None]
    config_saves: list[dict[str, JsonValue]]
    environment_saves: list[dict[str, str | None]]
    audit: list[Audit]
    upload: Upload | None


# the two methods the theme routes call on proxy_config
class ThemeConfigReader(Protocol):
    async def get_config(self) -> dict[str, JsonValue]: ...

    async def save_config(self, *, new_config: dict[str, JsonValue]) -> None: ...

    async def save_environment_variables(self, changes: dict[str, str | None]) -> None: ...


class FakeProxyConfig(ThemeConfigReader):
    def __init__(self, config: dict[str, JsonValue]) -> None:
        self.config = config
        self.saved: list[dict[str, JsonValue]] = []
        self.environment_saves: list[dict[str, str | None]] = []

    @override
    async def get_config(self) -> dict[str, JsonValue]:
        return self.config

    @override
    async def save_config(self, *, new_config: dict[str, JsonValue]) -> None:
        self.saved.append(new_config)

    @override
    async def save_environment_variables(self, changes: dict[str, str | None]) -> None:
        self.environment_saves.append(changes)


# PATCH runs create_config_audit_log synchronously, so the audit is recorded before its task starts
class AuditRecorder:
    def __init__(self) -> None:
        self.entries: list[Audit] = []

    def record(
        self, user_api_key_dict: UserAPIKeyAuth, **kwargs: JsonValue
    ) -> Coroutine[None, None, None]:
        self.entries.append(
            {
                "before": kwargs["before_value"],
                "after": kwargs["after_value"],
                "user_id": user_api_key_dict.user_id,
            }
        )
        return asyncio.sleep(0)


# the proxy module the handlers import their config and audit from
class ProxyServer(types.ModuleType):
    proxy_config: FakeProxyConfig
    store_model_in_db: bool
    create_config_audit_log: AuditCall

    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.audit = AuditRecorder()
        self.proxy_config = FakeProxyConfig({})
        self.store_model_in_db = False
        self.create_config_audit_log = self.audit.record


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


# the management routes with the call's caller in place of the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def environment_snapshot() -> dict[str, str | None]:
    snapshot: dict[str, str | None] = {}
    for name in ENVIRONMENT_NAMES:
        snapshot[name] = os.environ.get(name)
    return snapshot


def apply_environment(values: dict[str, str]) -> None:
    for name in ENVIRONMENT_NAMES:
        os.environ.pop(name, None)
    for name, value in values.items():
        os.environ[name] = value


def written_size(directory: Path) -> int:
    if not directory.is_dir():
        return 0
    return sum(entry.stat().st_size for entry in directory.iterdir())


def normalized_upload(fields: dict[str, JsonValue], directory: Path) -> Upload:
    name = GENERATED_NAME.sub("logo_<uuid>", TEXT.validate_python(fields["filename"]), count=1)
    fields["filename"] = name
    fields["file_path"] = f"{UPLOADS_PREFIX}/{name}"
    return {
        "filename": name,
        "file_path": f"{UPLOADS_PREFIX}/{name}",
        "file_size": NUMBER.validate_python(fields["file_size"]),
        "written": written_size(directory),
    }


class Session:
    def __init__(self, input_value: Input) -> None:
        self.input = input_value
        self.config = FakeProxyConfig(input_value["config"])
        self.audit = AuditRecorder()
        self.caller = UserAPIKeyAuth(
            user_id="oracle",
            user_role=LitellmUserRoles(input_value["role"]),
        )
        self.client = TestClient(App(self.caller), raise_server_exceptions=False)
        PROXY.proxy_config = self.config
        PROXY.store_model_in_db = input_value["store_model_in_db"]
        PROXY.create_config_audit_log = self.audit.record

    def send(self, method: str, path: str, payload: dict[str, JsonValue] | None) -> Response:
        if payload is None:
            return self.client.request(method, path)
        return self.client.request(method, path, json=payload)

    def answer(self, status: int, body: JsonValue, upload: Upload | None) -> Answer:
        return {
            "status": status,
            "body": body,
            "environment": environment_snapshot(),
            "config_saves": self.config.saved,
            "environment_saves": self.config.environment_saves,
            "audit": self.audit.entries,
            "upload": upload,
        }

    def json_answer(self, method: str, path: str, payload: dict[str, JsonValue] | None) -> Answer:
        response = self.send(method, path, payload)
        body = JSON.validate_json(response.content)
        return self.answer(response.status_code, body, None)

    def upload_answer(self) -> Answer:
        content = bytes([self.input["content_byte"]]) * self.input["content_size"]
        with TemporaryDirectory() as home:
            root = Path(home)
            package = root / "proxy"
            package.mkdir()
            proxy_setting_endpoints.__file__ = str(package / "proxy_setting_endpoints.py")
            response = self.client.post(
                UPLOAD_PATH, files={"file": (self.input["filename"], content)}
            )
            fields = JSON_OBJECT.validate_json(response.content)
            if response.status_code == HTTPStatus.OK:
                upload = normalized_upload(fields, root / "uploads")
            else:
                upload = None
        return self.answer(response.status_code, fields, upload)


def run(input_value: Input) -> Answer:
    apply_environment(input_value["environment"])
    session = Session(input_value)
    if input_value["operation"] == "get":
        return session.json_answer("GET", GET_PATH, None)
    if input_value["operation"] == "update":
        return session.json_answer("PATCH", UPDATE_PATH, input_value["body"])
    return session.upload_answer()
