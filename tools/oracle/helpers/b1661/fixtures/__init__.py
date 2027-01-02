import sys
import types
from collections.abc import Awaitable, Callable
from typing import Final, Literal, Required, TypeAlias, TypedDict, TypeVar, overload

import httpx
from fastapi import FastAPI, Request
from fastapi.responses import JSONResponse
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_utils.encrypt_decrypt_utils import (
    decrypt_value_helper,
    encrypt_value_helper,
)
from litellm.proxy.db.exception_handler import PrismaDBExceptionHandler
from litellm.proxy.ui_crud_endpoints.proxy_setting_endpoints import router
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
SALT_KEY_ENV: Final = "LITELLM_SALT_KEY"
SALT_KEY: Final = "b1661-oracle-key"
SSO_ROW_ID: Final = "sso_config"
ENVIRONMENT_VARIABLES: Final = "environment_variables"
GET_PATH: Final = "/get/sso_settings"
UPDATE_PATH: Final = "/update/sso_settings"
SSO_ENV_VARS: Final = (
    "GOOGLE_CLIENT_ID",
    "GOOGLE_CLIENT_SECRET",
    "MICROSOFT_CLIENT_ID",
    "MICROSOFT_CLIENT_SECRET",
    "MICROSOFT_TENANT",
    "GENERIC_CLIENT_ID",
    "GENERIC_CLIENT_SECRET",
    "GENERIC_AUTHORIZATION_ENDPOINT",
    "GENERIC_TOKEN_ENDPOINT",
    "GENERIC_USERINFO_ENDPOINT",
    "GENERIC_SCOPE",
    "SAML_IDP_METADATA_URL",
    "SAML_IDP_METADATA_XML",
    "SAML_SP_ENTITY_ID",
    "SAML_ALLOW_UNSOLICITED",
    "PROXY_BASE_URL",
)
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


class Call(TypedDict, total=False):
    request: Required[Literal["get", "patch"]]
    body: JsonValue
    database: bool
    store_model_in_db: bool
    reload_error: Literal["database_unavailable", "other"] | None
    sso_settings: JsonValue
    environment_variables: JsonValue
    environment: dict[str, str]


class Input(TypedDict):
    calls: list[Call]


class Answer(TypedDict):
    status: int
    body: JsonValue
    sso_settings: JsonValue
    environment_variables: JsonValue
    environment: dict[str, str]


class SsoRow:
    def __init__(self, sso_settings: JsonValue) -> None:
        self.id = SSO_ROW_ID
        self.sso_settings = sso_settings


# the SSO table: one row, and a Json column Prisma hands back already parsed
class SsoTable:
    def __init__(self, sso_settings: JsonValue | None) -> None:
        self.row = None if sso_settings is None else SsoRow(sso_settings)

    async def find_unique(self, *, where: dict[str, str]) -> SsoRow | None:
        del where
        return self.row

    async def upsert(self, *, where: dict[str, str], data: dict[str, dict[str, str]]) -> SsoRow:
        del where
        self.row = SsoRow(BODY.validate_json(data["create"]["sso_settings"]))
        return self.row


class ConfigRow:
    def __init__(self, param_name: str, param_value: JsonValue) -> None:
        self.param_name = param_name
        self.param_value = param_value


# the LiteLLM_Config table's environment_variables row
class ConfigTable:
    def __init__(self, param_value: JsonValue | None) -> None:
        self.row = None if param_value is None else ConfigRow(ENVIRONMENT_VARIABLES, param_value)

    async def find_unique(self, *, where: dict[str, str]) -> ConfigRow | None:
        del where
        return self.row

    async def update(self, *, where: dict[str, str], data: dict[str, str]) -> ConfigRow:
        del where
        self.row = ConfigRow(ENVIRONMENT_VARIABLES, data["param_value"])
        return self.row


class FakeDb:
    def __init__(self, sso: SsoTable, config: ConfigTable) -> None:
        self.litellm_ssoconfig = sso
        self.litellm_config = config


class FakePrisma:
    def __init__(self, sso: SsoTable, config: ConfigTable) -> None:
        self.db = FakeDb(sso, config)


# proxy_config as the endpoint uses it: the config load, and the real codec helpers
class ProxyConfig:
    def __init__(self, reload_error: Literal["database_unavailable", "other"] | None) -> None:
        self.reload_error = reload_error

    async def get_config(self) -> dict[str, JsonValue]:
        if self.reload_error is None:
            return {}
        if self.reload_error == "database_unavailable":
            raise httpx.ConnectError("database unavailable")
        raise RuntimeError("the config could not be reloaded")

    def _encrypt_env_variables(
        self, environment_variables: dict[str, JsonValue]
    ) -> dict[str, JsonValue]:
        encrypted: dict[str, JsonValue] = {}
        for key, value in environment_variables.items():
            match value:
                case str() as text:
                    ciphertext: str = encrypt_value_helper(value=text)
                    encrypted[key] = ciphertext
                case (None | bool() | int() | float() | list() | dict()) as kept:
                    encrypted[key] = kept
        return encrypted

    def _decrypt_db_variables(self, variables_dict: dict[str, JsonValue]) -> dict[str, JsonValue]:
        decrypted: dict[str, JsonValue] = {}
        for key, value in variables_dict.items():
            match value:
                case str() as text:
                    decrypted[key] = decrypt_value_helper(
                        value=text, key=key, return_original_value=True
                    )
                case (None | bool() | int() | float() | list() | dict()) as kept:
                    decrypted[key] = kept
        return decrypted


async def create_config_audit_log(**_options: JsonValue) -> None: ...


# the proxy module both endpoints read their database, flags and helpers from
class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None
        self.proxy_config: ProxyConfig = ProxyConfig(None)
        self.store_model_in_db: bool = False
        self.general_settings: dict[str, str] = {}
        self.master_key: str | None = None
        self.redis_usage_cache: None = None
        self.create_config_audit_log = create_config_audit_log


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


# the lookup FastAPI makes for the key check, answered for every callback the route declares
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


# the settings routes with an internal user in place of the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(router)
        self.add_exception_handler(Exception, unhandled)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


# proxy_server's unhandled-error handler: the same 503 and 500 bodies for a route exception
async def unhandled(request: Request, exc: Exception) -> JSONResponse:
    del request
    if PrismaDBExceptionHandler.is_database_service_unavailable_error_in_chain(exc):
        unavailable = PrismaDBExceptionHandler.service_unavailable_proxy_exception(exc)
        error_fields: dict[str, JsonValue] = {
            "message": unavailable.message,
            "type": unavailable.type,
            "param": unavailable.param,
            "code": unavailable.code,
        }
        status = int(unavailable.code)
    else:
        status = 500
        error_fields = {"message": "Internal server error", "type": "internal_server_error"}
    content = {"error": error_fields}
    return JSONResponse(status_code=status, content=content)
