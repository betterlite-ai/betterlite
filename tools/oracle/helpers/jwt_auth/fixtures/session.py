import asyncio
from typing import Final, Literal

from litellm.proxy._types import (
    JWTAuthBuilderResult,
    LiteLLM_JWTAuth,
    LiteLLM_UserTable,
    ProxyException,
)
from litellm.proxy.auth import handle_jwt
from litellm.proxy.auth.handle_jwt import JWTAuthManager, JWTHandler, JWTIdentity
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.utils import PrismaClient, ProxyLogging
from opentelemetry.trace import Span
from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict, override

JsonRow = dict[str, JsonValue]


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
    is_proxy_admin: bool
    claims: JsonRow
    team_id: NotRequired[str]
    user_id: NotRequired[str]
    user_email: NotRequired[str]
    org_id: NotRequired[str]
    end_user_id: NotRequired[str]
    agent_id: NotRequired[str]
    mode: NotRequired[Literal["authorize_result", "resolve_identity"]]
    settings: NotRequired[HandlerSettings]


def builder_result(input_value: Input) -> JWTAuthBuilderResult:
    return JWTAuthBuilderResult(
        is_proxy_admin=input_value["is_proxy_admin"],
        team_object=None,
        user_object=None,
        end_user_object=None,
        org_object=None,
        token=input_value["token"],
        team_id=input_value.get("team_id"),
        user_id=input_value.get("user_id"),
        user_email=input_value.get("user_email"),
        end_user_id=input_value.get("end_user_id"),
        org_id=input_value.get("org_id"),
        team_membership=None,
        jwt_claims=input_value["claims"],
        agent_id=input_value.get("agent_id"),
    )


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


class Resolve:
    def __init__(self, input_value: Input) -> None:
        self.input = input_value
        self.events: list[str] = []
        given = input_value.get("settings")
        settings: HandlerSettings = HandlerSettings() if given is None else given
        self.jwtauth = LiteLLM_JWTAuth(
            user_id_jwt_field=settings.get("user_id_jwt_field"),
            user_email_jwt_field=settings.get("user_email_jwt_field"),
            user_allowed_email_domain=settings.get("user_allowed_email_domain"),
        )

    async def absent_user(
        self,
        user_id: str | None,
        prisma_client: PrismaClient | None,
        user_api_key_cache: UserApiKeyCache,
        user_id_upsert: bool,
        parent_otel_span: Span | None = None,
        proxy_logging_obj: ProxyLogging | None = None,
        sso_user_id: str | None = None,
        user_email: str | None = None,
        check_db_only: bool | None = None,
    ) -> LiteLLM_UserTable | None:
        del prisma_client, user_api_key_cache, user_id_upsert, parent_otel_span
        del proxy_logging_obj, sso_user_id, user_email, check_db_only
        if user_id is not None:
            self.events.append("identity")
        return None

    async def value(self) -> JsonRow:
        cache = UserApiKeyCache()
        logging = ProxyLogging(user_api_key_cache=cache)
        handler = ScriptedHandler(self.input["claims"], self.events)
        handler.update_environment(
            prisma_client=None,
            user_api_key_cache=cache,
            litellm_jwtauth=self.jwtauth,
        )
        original = handle_jwt.get_user_object
        handle_jwt.get_user_object = self.absent_user
        try:
            identity = await JWTAuthManager.resolve_identity(
                self.input["token"], handler, None, cache, None, logging
            )
        except ProxyException as error:
            return self.payload(identity=None, error=error_fields(error))
        finally:
            handle_jwt.get_user_object = original
        return self.payload(identity=identity_fields(identity), error=None)

    def payload(self, *, identity: JsonRow | None, error: JsonRow | None) -> JsonRow:
        warnings: list[str] = []
        payload: JsonRow = {
            "identity": identity,
            "error": error,
            "warnings": JSON.validate_python(warnings),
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
    mode = input_value.get("mode", "authorize_result")
    if mode == "resolve_identity":
        return JSON.validate_python(asyncio.run(Resolve(input_value).value()))
    auth = JWTAuthManager.user_api_key_auth_from_result(builder_result(input_value))
    return JSON.validate_python(ROW.validate_json(auth.model_dump_json()))
