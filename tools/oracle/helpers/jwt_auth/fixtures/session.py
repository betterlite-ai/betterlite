import asyncio
from logging import WARNING, Handler, Logger, LogRecord, getLogger
from typing import Final, Literal, NotRequired, Protocol, TypeAlias, TypedDict, Unpack, cast

from litellm.proxy._types import LiteLLM_JWTAuth, LiteLLM_UserTable, ProxyException, UserAPIKeyAuth
from litellm.proxy.auth import handle_jwt
from litellm.proxy.auth.handle_jwt import JWTAuthManager, JWTHandler, JWTIdentity
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.utils import PrismaClient, ProxyLogging
from opentelemetry.trace import Span
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

JsonRow = dict[str, JsonValue]
LookupArgument: TypeAlias = str | bool | None | Span | PrismaClient | UserApiKeyCache | ProxyLogging

# LiteLLM's verbose_proxy_logger writes to the logger named "LiteLLM Proxy"
PROXY_LOGGER: Final = "LiteLLM Proxy"


class Row(TypedDict):
    user_role: str | None
    user_id: str | None
    user_email: str | None
    team_id: str | None
    org_id: str | None
    end_user_id: str | None
    agent_id: str | None
    jwt_claims: JsonRow
    user_tpm_limit: int | None
    user_rpm_limit: int | None


ROW: Final[TypeAdapter[Row]] = TypeAdapter(Row)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class HandlerSettings(TypedDict, total=False):
    user_id_jwt_field: str | None
    user_email_jwt_field: str | None
    user_allowed_email_domain: str | None


class Input(TypedDict):
    token: str
    claims: JsonRow
    mode: NotRequired[Literal["compose", "resolve_identity"]]
    settings: NotRequired[HandlerSettings]


class WarningCapture(Handler):
    def __init__(self) -> None:
        super().__init__(level=WARNING)
        self.messages: list[str] = []

    @override
    def emit(self, record: LogRecord) -> None:
        self.messages.append(record.getMessage())


class ScriptedHandler(JWTHandler):
    def __init__(self, claims: JsonRow, events: list[str]) -> None:
        super().__init__()
        self.claims = claims
        self.events = events

    @override
    async def auth_jwt(self, token: str) -> JsonRow:
        del token
        self.events.append("authenticate")
        return self.claims


PROXY_ERROR: type[ProxyException] = ProxyException


class Lookup(Protocol):
    async def __call__(
        self, user_id: str | None, *args: LookupArgument, **kwargs: LookupArgument
    ) -> LiteLLM_UserTable | None: ...


class UserLookup(Protocol):
    get_user_object: Lookup


class AuthResult(TypedDict):
    jwt_claims: JsonRow


class AuthOptions(TypedDict):
    api_key: str
    jwt_handler: JWTHandler
    request_data: JsonRow
    general_settings: JsonRow
    route: str
    prisma_client: None
    user_api_key_cache: UserApiKeyCache
    parent_otel_span: None
    proxy_logging_obj: ProxyLogging
    request_headers: None
    request_method: str


class AuthManager(Protocol):
    async def auth_builder(self, **kwargs: Unpack[AuthOptions]) -> AuthResult: ...

    def user_api_key_auth_from_result(self, result: AuthResult) -> UserAPIKeyAuth: ...


class Resolve:
    def __init__(self, input_value: Input) -> None:
        self.input = input_value
        self.events: list[str] = []
        self.warnings = WarningCapture()
        given = input_value.get("settings")
        settings: HandlerSettings = HandlerSettings() if given is None else given
        self.jwtauth = LiteLLM_JWTAuth(
            user_id_jwt_field=settings.get("user_id_jwt_field"),
            user_email_jwt_field=settings.get("user_email_jwt_field"),
            user_allowed_email_domain=settings.get("user_allowed_email_domain"),
        )

    async def absent_user(
        self, user_id: str | None, *_args: LookupArgument, **_kwargs: LookupArgument
    ) -> LiteLLM_UserTable | None:
        if user_id is not None:
            self.events.append("identity")
        return None

    async def value(self) -> JsonRow:
        cache = UserApiKeyCache()
        handler = ScriptedHandler(self.input["claims"], self.events)
        handler.update_environment(
            prisma_client=None,
            user_api_key_cache=cache,
            litellm_jwtauth=self.jwtauth,
        )
        logging = ProxyLogging(user_api_key_cache=cache)
        logger: Logger = getLogger(PROXY_LOGGER)
        logger.addHandler(self.warnings)
        # each helper call runs in its own process, so the loader assignment needs no restore
        lookup = cast(UserLookup, handle_jwt)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L90
        lookup.get_user_object = self.absent_user
        try:
            if self.input.get("mode") == "resolve_identity":
                payload = await self.resolved(handler, cache, logging)
            else:
                payload = await self.composed(handler, cache, logging)
        finally:
            logger.removeHandler(self.warnings)
        return payload

    async def composed(
        self,
        handler: ScriptedHandler,
        cache: UserApiKeyCache,
        logging: ProxyLogging,
    ) -> JsonRow:
        try:
            manager = cast(AuthManager, JWTAuthManager)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2391-L2406
            result = await manager.auth_builder(
                api_key=self.input["token"],
                jwt_handler=handler,
                request_data={},
                general_settings={},
                route="/v1/chat/completions",
                prisma_client=None,
                user_api_key_cache=cache,
                parent_otel_span=None,
                proxy_logging_obj=logging,
                request_headers=None,
                request_method="POST",
            )
            auth = manager.user_api_key_auth_from_result(result)
        except PROXY_ERROR as error:
            return self.auth_payload(None, error_fields(error))
        fields = JSON.validate_python(ROW.validate_json(auth.model_dump_json()))
        return self.auth_payload(fields, None)

    async def resolved(
        self,
        handler: ScriptedHandler,
        cache: UserApiKeyCache,
        logging: ProxyLogging,
    ) -> JsonRow:
        try:
            identity = await JWTAuthManager.resolve_identity(
                self.input["token"], handler, None, cache, None, logging
            )
        except PROXY_ERROR as error:
            return self.identity_payload(None, error_fields(error))
        return self.identity_payload(identity_fields(identity), None)

    def auth_payload(self, fields: JsonValue, error: JsonRow | None) -> JsonRow:
        payload: JsonRow = {
            "auth": fields,
            "error": error,
            "warnings": JSON.validate_python(self.warnings.messages),
            "effects": JSON.validate_python(self.events),
        }
        return payload

    def identity_payload(self, identity: JsonRow | None, error: JsonRow | None) -> JsonRow:
        payload: JsonRow = {
            "identity": identity,
            "error": error,
            "warnings": JSON.validate_python(self.warnings.messages),
            "effects": JSON.validate_python(self.events),
        }
        return payload


def error_fields(error: ProxyException) -> JsonRow:
    return {
        "status": status_of(error.code),
        "type": error.type,
        "param": error.param,
        "code": error.code,
    }


def status_of(code: str) -> int | None:
    try:
        return int(code)
    except ValueError:
        return None


def identity_fields(identity: JWTIdentity) -> JsonRow:
    return {
        "user_id": identity.user_id,
        "agent_id": identity.agent_id,
        "user_object": None,
    }


def run(input_value: Input) -> JsonValue:
    payload = asyncio.run(Resolve(input_value).value())
    return JSON.validate_python(payload)
