import asyncio
import contextlib
import io
import logging
import sys
from enum import Enum
from types import ModuleType
from typing import Final, Literal, NotRequired, TypedDict

import litellm
from fastapi import HTTPException
from litellm.proxy._types import ProxyException, UserAPIKeyAuth
from litellm.proxy.auth import auth_exception_handler, auth_utils, user_api_key_auth as post_checks
from pydantic import JsonValue, TypeAdapter, ValidationError
from starlette.requests import Request
from starlette.types import Scope
from typing_extensions import override

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
ROUTE: Final = "/v1/chat/completions"
JSON_OBJECT: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
VALIDATED_FIELDS: Final = ("user_id", "team_id", "end_user_id", "project_id", "models")


class WarningCall(TypedDict):
    custom_auth_configured: bool
    run_common_checks: bool


class PostScript(TypedDict):
    post_enabled: NotRequired[bool]
    run_common_checks: NotRequired[bool]
    end_user_id: NotRequired[bool]
    end_user_row: NotRequired[bool]
    end_user_budget_exceeded: NotRequired[bool]
    access_denied: NotRequired[bool]
    expiry: NotRequired[str | None]
    models: NotRequired[list[str]]
    free: NotRequired[bool]
    key_model_max_budget: NotRequired[bool]
    token: NotRequired[str | None]
    user_id: NotRequired[str | None]
    user_budget: NotRequired[dict[str, float] | None]
    end_user_model_max_budget: NotRequired[bool]
    project_id: NotRequired[str | None]
    project_row: NotRequired[bool]
    start_metadata: NotRequired[bool]


class Call(TypedDict):
    function: Literal["log_flags", "validate_result", "post_checks"]
    warning_calls: NotRequired[list[WarningCall]]
    reservation_calls: NotRequired[list[bool]]
    responses: NotRequired[list[JsonValue]]
    post: NotRequired[PostScript]


class RaisedView(TypedDict):
    type: str
    code: str
    param: str | None
    message: str


class TokenView(TypedDict):
    user_model_max_budget: JsonValue
    project_metadata: JsonValue
    project_alias: JsonValue


class PostAnswer(TypedDict):
    calls: list[str]
    token: TokenView
    raised: RaisedView | None


class LogFlagsAnswer(TypedDict):
    warning_messages: list[str | None]
    reservation_messages: list[str | None]


class OutcomeView(TypedDict):
    accepted: bool
    fields: dict[str, JsonValue | None] | None
    error_type: str | None
    code: str | None
    param: str | None
    authentication_prefix: bool


class ValidateAnswer(TypedDict):
    outcomes: list[OutcomeView]


Answer = LogFlagsAnswer | ValidateAnswer | PostAnswer


class CapturingHandler(logging.Handler):
    def __init__(self) -> None:
        super().__init__()
        self.messages: Final[list[str]] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append(record.getMessage())


def log_flags(call: Call) -> LogFlagsAnswer:
    logger = logging.Logger("oracle-custom-auth")
    handler = CapturingHandler()
    logger.addHandler(handler)
    warning_messages: list[str | None] = []
    for warning in call.get("warning_calls", []):
        before = len(handler.messages)
        auth_utils.warn_once_if_custom_auth_skips_common_checks(
            custom_auth_configured=warning["custom_auth_configured"],
            run_common_checks=warning["run_common_checks"],
            logger=logger,
        )
        warning_messages.append(
            handler.messages[-1] if len(handler.messages) > before else None
        )
    reservation_messages: list[str | None] = []
    for disabled in call.get("reservation_calls", []):
        before = len(handler.messages)
        auth_utils.log_once_if_budget_reservation_disabled(
            disabled=disabled, logger=logger
        )
        reservation_messages.append(
            handler.messages[-1] if len(handler.messages) > before else None
        )
    return LogFlagsAnswer(
        warning_messages=warning_messages,
        reservation_messages=reservation_messages,
    )


def validate_result(call: Call) -> ValidateAnswer:
    outcomes: list[OutcomeView] = []
    for response in call.get("responses", []):
        try:
            token = UserAPIKeyAuth.model_validate(response)
        except ValidationError as error:
            exception = auth_exception_handler._as_proxy_exception(error)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47
            outcomes.append(
                OutcomeView(
                    accepted=False,
                    fields=None,
                    error_type=error_text(exception.type),
                    code=str(exception.code),
                    param=exception.param,
                    authentication_prefix=exception.message.startswith(
                        "Authentication Error, "
                    ),
                )
            )
            continue
        dumped = JSON_OBJECT.validate_json(token.model_dump_json())
        outcomes.append(
            OutcomeView(
                accepted=True,
                fields={name: dumped.get(name) for name in VALIDATED_FIELDS},
                error_type=None,
                code=None,
                param=None,
                authentication_prefix=False,
            )
        )
    return ValidateAnswer(outcomes=outcomes)


def error_text(value: object) -> str:
    if isinstance(value, Enum):
        return str(value.value)
    return str(value)


def raised_view(raised: ProxyException) -> RaisedView:
    return RaisedView(
        type=error_text(raised.type),
        code=str(raised.code),
        param=raised.param,
        message=raised.message,
    )


class ProjectRow:
    def __init__(self, metadata: dict[str, JsonValue], alias: str) -> None:
        self.metadata: Final[dict[str, JsonValue]] = metadata
        self.project_alias: Final[str] = alias


class Episode:
    def __init__(self, script: PostScript, token: UserAPIKeyAuth) -> None:
        self.script: Final[PostScript] = script
        self.token: Final[UserAPIKeyAuth] = token
        self.calls: Final[list[str]] = []
        self.models: Final[list[str]] = list(script.get("models", []))

    def push(self, name: str) -> None:
        self.calls.append(name)

    async def lookup_end_user(self, **kwargs: object) -> tuple[UserAPIKeyAuth, object | None]:
        del kwargs
        self.push("lookup_end_user")
        return_object = object() if self.script.get("end_user_row") is True else None
        return self.token, return_object

    async def end_user_budget(self, **kwargs: object) -> None:
        del kwargs
        self.push("end_user_budget")
        if self.script.get("end_user_budget_exceeded") is True:
            raise litellm.BudgetExceededError(
                current_cost=10.0, max_budget=5.0, message="budget reached"
            )

    async def access(self, **kwargs: object) -> None:
        del kwargs
        self.push("access")
        if self.script.get("access_denied") is True:
            raise HTTPException(status_code=403, detail="model not allowed")

    async def model_from_request(self, **kwargs: object) -> str | None:
        del kwargs
        self.push("models")
        return self.models.pop(0) if self.models else None

    async def is_zero(self, **kwargs: object) -> bool:
        del kwargs
        self.push("zero_cost")
        return self.script.get("free") is True

    async def key_budget(self, **kwargs: object) -> None:
        del kwargs
        self.push("key_budget")

    async def read_user_budget(self, **kwargs: object) -> dict[str, float] | None:
        del kwargs
        self.push("user_budget")
        return self.script.get("user_budget")

    async def project(self, **kwargs: object) -> ProjectRow | None:
        del kwargs
        project_id = self.script.get("project_id")
        self.push(f"project:{project_id}")
        if self.script.get("project_row") is not True:
            return None
        return ProjectRow({"team": "t1"}, "new")


class Limiter:
    def __init__(self, episode: Episode) -> None:
        self.episode: Final[Episode] = episode

    async def is_user_within_model_budget(self, **kwargs: object) -> None:
        del kwargs
        self.episode.push("user_model")

    async def is_end_user_within_model_budget(self, **kwargs: object) -> None:
        del kwargs
        self.episode.push("end_user_model")


class ProxyServer(ModuleType):
    general_settings: dict[str, JsonValue] | None = None
    llm_model_list: list[object] | None = None
    llm_router: object | None = None
    model_max_budget_limiter: Limiter | None = None
    prisma_client: object | None = None
    proxy_logging_obj: object | None = None
    user_api_key_cache: object | None = None


def build_token(script: PostScript) -> UserAPIKeyAuth:
    fields: dict[str, object] = {
        "token": script.get("token"),
        "user_id": script.get("user_id"),
        "end_user_id": "eu-1" if script.get("end_user_id") is True else None,
        "expires": script.get("expiry"),
        "end_user_model_max_budget": (
            {"gpt-4": 3.0} if script.get("end_user_model_max_budget") is True else None
        ),
        "project_id": script.get("project_id"),
        "project_metadata": None,
        "project_alias": None,
    }
    if script.get("key_model_max_budget") is True:
        fields["model_max_budget"] = {"gpt-4": 5.0}
    if script.get("project_id") is not None and script.get("start_metadata") is True:
        fields["project_metadata"] = {"who": "keep"}
        fields["project_alias"] = "old"
    return UserAPIKeyAuth.model_validate(fields)


async def post_script(script: PostScript) -> PostAnswer:
    token = build_token(script)
    if script.get("post_enabled") is not True:
        return PostAnswer(calls=[], token=token_view(token), raised=None)
    episode = Episode(script, token)
    proxy = ProxyServer(PROXY_MODULE)
    general_settings: dict[str, JsonValue] = {
        "custom_auth_run_common_checks": script.get("run_common_checks") is True
    }
    proxy.general_settings = general_settings
    proxy.llm_model_list = []
    proxy.llm_router = object()
    proxy.model_max_budget_limiter = Limiter(episode)
    proxy.prisma_client = object()
    proxy.proxy_logging_obj = object()
    proxy.user_api_key_cache = object()
    originals: dict[str, object] = {
        "_lookup_end_user_and_apply_budget": post_checks._lookup_end_user_and_apply_budget,  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3637
        "_check_end_user_budget": post_checks._check_end_user_budget,  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L1644
        "_enforce_key_and_fallback_model_access": post_checks._enforce_key_and_fallback_model_access,  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3699
        "_get_model_from_request_context": post_checks._get_model_from_request_context,  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L206
        "_is_model_cost_zero": post_checks._is_model_cost_zero,  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L454
        "_check_key_model_budget_with_fallback": post_checks._check_key_model_budget_with_fallback,  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L417
        "_read_user_model_max_budget": post_checks._read_user_model_max_budget,  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L348
        "get_project_object": post_checks.get_project_object,
    }
    previous = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = proxy
    setattr_fakes(post_checks, episode)
    headers: list[tuple[bytes, bytes]] = []
    scope: Scope = {"type": "http", "method": "POST", "path": ROUTE, "headers": headers}
    request = Request(scope=scope)
    try:
        result = await post_checks._run_post_custom_auth_checks(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3769
            valid_token=token,
            request=request,
            request_data={},
            route=ROUTE,
            parent_otel_span=None,
        )
    except (HTTPException, ProxyException, litellm.BudgetExceededError) as raised:
        exception = auth_exception_handler._as_proxy_exception(raised)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47
        return PostAnswer(
            calls=episode.calls, token=token_view(token), raised=raised_view(exception)
        )
    finally:
        restore_fakes(post_checks, originals)
        if previous is None:
            del sys.modules[PROXY_MODULE]
        else:
            sys.modules[PROXY_MODULE] = previous
    return PostAnswer(calls=episode.calls, token=token_view(result), raised=None)


def token_view(token: UserAPIKeyAuth) -> TokenView:
    dumped = JSON_OBJECT.validate_json(token.model_dump_json())
    return TokenView(
        user_model_max_budget=dumped.get("user_model_max_budget"),
        project_metadata=dumped.get("project_metadata"),
        project_alias=dumped.get("project_alias"),
    )


def setattr_fakes(module: ModuleType, episode: Episode) -> None:
    setattr(module, "_lookup_end_user_and_apply_budget", episode.lookup_end_user)
    setattr(module, "_check_end_user_budget", episode.end_user_budget)
    setattr(module, "_enforce_key_and_fallback_model_access", episode.access)
    setattr(module, "_get_model_from_request_context", episode.model_from_request)
    setattr(module, "_is_model_cost_zero", episode.is_zero)
    setattr(module, "_check_key_model_budget_with_fallback", episode.key_budget)
    setattr(module, "_read_user_model_max_budget", episode.read_user_budget)
    setattr(module, "get_project_object", episode.project)


def restore_fakes(module: ModuleType, originals: dict[str, object]) -> None:
    for name, original in originals.items():
        setattr(module, name, original)


def answer(call: Call) -> Answer:
    function = call["function"]
    if function == "log_flags":
        return log_flags(call)
    if function == "validate_result":
        return validate_result(call)
    return asyncio.run(post_script(call.get("post", PostScript())))


def run(input_value: Call) -> Answer:
    parsed = TypeAdapter(Call).validate_python(input_value)
    with contextlib.redirect_stdout(io.StringIO()):
        return answer(parsed)
