import os
import sys
from collections.abc import Awaitable, Callable, Generator
from contextlib import ExitStack, contextmanager
from types import ModuleType, SimpleNamespace
from typing import Final, Literal, TypeAlias, TypeVar, overload
from unittest.mock import patch

import httpx
import litellm
from fastapi import FastAPI, Request
from fastapi.responses import JSONResponse
from litellm.litellm_core_utils.safe_json_dumps import safe_dumps
from litellm.proxy._types import CommonProxyErrors, LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.common_utils.encrypt_decrypt_utils import (
    decrypt_value_helper,
    encrypt_value_helper,
)
from litellm.proxy.db.exception_handler import PrismaDBExceptionHandler
from litellm.proxy.management_endpoints import config_override_endpoints
from litellm.secret_managers import cyberark_secret_manager as cyberark
from litellm.types.secret_managers.main import KeyManagementSystem
from pydantic import JsonValue
from typing_extensions import override

from .records import JsonObject, PROXY_MODULE, SALT_KEY, SALT_KEY_ENV, StoredInput
from .transport import AsyncHandler, HashicorpVaultClient, SyncClient, SyncHandler, Transport

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]
_Default = TypeVar("_Default")


def encrypt_config(values: dict[str, JsonValue]) -> JsonObject:
    encrypted: JsonObject = {}
    for key, value in values.items():
        match value:
            case str() as text:
                encrypted[key] = encrypt_value_helper(value=text)
            case None | bool() | int() | float() | list() | dict() as kept:
                encrypted[key] = kept
    return encrypted


def decrypt_config(values: dict[str, JsonValue]) -> JsonObject:
    decrypted: JsonObject = {}
    for key, value in values.items():
        match value:
            case str() as text:
                decrypted[key] = decrypt_value_helper(
                    value=text, key=key, return_original_value=True
                )
            case None | bool() | int() | float() | list() | dict() as kept:
                decrypted[key] = kept
    return decrypted


class ProxyConfig:
    def __init__(self, transport: Transport) -> None:
        self.transport = transport
        self._cyberark_boot_env: dict[str, str | None] | None = None
        self._last_cyberark_config: JsonValue = None
        self._last_hashicorp_vault_config: JsonValue = None

    def _encrypt_env_variables(
        self, environment_variables: dict[str, JsonValue]
    ) -> JsonObject:
        return encrypt_config(environment_variables)

    def _decrypt_db_variables(self, variables_dict: dict[str, JsonValue]) -> JsonObject:
        return decrypt_config(variables_dict)

    def initialize_secret_manager(
        self, key_management_system: str | None, config_file_path: str | None = None
    ) -> None:
        del config_file_path
        if key_management_system is None:
            return
        if key_management_system == KeyManagementSystem.CYBERARK.value:
            cyberark.CyberArkSecretManager()
        elif key_management_system == KeyManagementSystem.HASHICORP_VAULT.value:
            litellm.secret_manager_client = HashicorpVaultClient()
        else:
            raise ValueError("unsupported key management system")


class Row:
    def __init__(self, config_value: JsonValue) -> None:
        self.config_value = config_value


class Table:
    def __init__(self, row: Row | None) -> None:
        self.row = row

    async def find_unique(self, *, where: dict[str, str]) -> Row | None:
        del where
        return self.row

    async def upsert(
        self, *, where: dict[str, str], data: dict[str, dict[str, str]]
    ) -> Row:
        del where
        row = Row(data["create"]["config_value"])
        self.row = row
        return row

    async def delete(self, *, where: dict[str, str]) -> None:
        del where
        if self.row is None:
            from prisma.errors import RecordNotFoundError

            raise RecordNotFoundError(
                {"user_facing_error": {"error_code": "P2025", "message": "Record to delete does not exist."}}
            )
        self.row = None


class FakeDb:
    def __init__(self, table: Table) -> None:
        self.litellm_configoverrides = table


class FakePrisma:
    def __init__(self, table: Table) -> None:
        self.db = FakeDb(table)


async def create_config_audit_log(**options: JsonValue) -> None:
    del options


class ProxyServer(ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None
        self.proxy_config = ProxyConfig(Transport())
        self.premium_user: bool = True
        self.CommonProxyErrors = CommonProxyErrors
        self.redis_usage_cache: None = None
        self.master_key: str | None = "b1648-oracle-master-key"
        self.general_settings: dict[str, JsonValue] = {}
        self.litellm_proxy_admin_name: str = "b1648-oracle-admin"
        self.create_config_audit_log = create_config_audit_log


PROXY: Final = ProxyServer(PROXY_MODULE)


def auth_for(role: Literal["admin", "viewer", "member"] | None) -> UserAPIKeyAuth:
    match role:
        case None | "admin":
            return UserAPIKeyAuth(
                user_id="b1648-oracle", user_role=LitellmUserRoles.PROXY_ADMIN
            )
        case "viewer":
            return UserAPIKeyAuth(
                user_id="b1648-viewer", user_role=LitellmUserRoles.PROXY_ADMIN_VIEW_ONLY
            )
        case "member":
            return UserAPIKeyAuth(
                user_id="b1648-member", user_role=LitellmUserRoles.INTERNAL_USER
            )


class AuthCaller:
    def __init__(self) -> None:
        self.caller = auth_for(None)

    def __call__(self) -> UserAPIKeyAuth:
        return self.caller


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
    def get(
        self, key: AuthCheck, default: _Default | None = None, /
    ) -> AuthAnswer | _Default:
        del key, default
        return self.answer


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
        return JSONResponse(
            status_code=int(unavailable.code), content={"error": error_fields}
        )
    return JSONResponse(
        status_code=500,
        content={
            "error": {"message": "Internal server error", "type": "internal_server_error"}
        },
    )


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: AuthCaller) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(caller)
        self.include_router(config_override_endpoints.router)
        self.add_exception_handler(Exception, unhandled)


def ssl_verify(params: dict[str, JsonValue]) -> bool:
    verify = params["ssl_verify"]
    if not isinstance(verify, bool):
        raise ValueError("ssl_verify must be a boolean")
    return verify


def sync_handler(params: dict[str, JsonValue]) -> SyncHandler:
    return SyncHandler(SyncClient(PROXY.proxy_config.transport, ssl_verify(params), None))


def async_handler(
    llm_provider: object, params: dict[str, JsonValue]
) -> AsyncHandler:
    del llm_provider
    return AsyncHandler(PROXY.proxy_config.transport, ssl_verify(params))


def certificate_client(*, cert: tuple[str, str], verify: bool) -> SyncClient:
    return SyncClient(PROXY.proxy_config.transport, verify, cert)


def seed_row(stored: StoredInput | None) -> Row | None:
    if stored is None:
        return None
    value = stored["config_value"]
    match value:
        case dict() as entries:
            return Row(safe_dumps(encrypt_config(entries)))
        case None | bool() | int() | float() | str() | list():
            return Row(value)


@contextmanager
def patched(transport: Transport) -> Generator[None]:
    saved_proxy_server = sys.modules.get(PROXY_MODULE)
    saved_salt = os.environ.get(SALT_KEY_ENV)
    saved_audit = litellm.store_audit_logs
    saved_environment = {
        name: value for name, value in os.environ.items() if name.startswith("CYBERARK_")
    }
    PROXY.proxy_config = ProxyConfig(transport)
    sys.modules[PROXY_MODULE] = PROXY
    litellm.store_audit_logs = False
    litellm.secret_manager_client = None
    os.environ[SALT_KEY_ENV] = SALT_KEY
    fake_httpx = SimpleNamespace(
        Client=certificate_client,
        HTTPStatusError=httpx.HTTPStatusError,
        Timeout=httpx.Timeout,
        Response=httpx.Response,
    )
    try:
        with ExitStack() as stack:
            stack.enter_context(
                patch.object(cyberark, "_get_httpx_client", sync_handler)
            )
            stack.enter_context(patch.object(cyberark, "httpx", fake_httpx))
            stack.enter_context(
                patch.object(
                    config_override_endpoints, "get_async_httpx_client", async_handler
                )
            )
            for name in saved_environment:
                del os.environ[name]
            yield
    finally:
        if saved_proxy_server is None:
            del sys.modules[PROXY_MODULE]
        else:
            sys.modules[PROXY_MODULE] = saved_proxy_server
        if saved_salt is None:
            del os.environ[SALT_KEY_ENV]
        else:
            os.environ[SALT_KEY_ENV] = saved_salt
        litellm.store_audit_logs = saved_audit
        litellm.secret_manager_client = None
        for name in [name for name in os.environ if name.startswith("CYBERARK_")]:
            del os.environ[name]
        os.environ.update(saved_environment)
