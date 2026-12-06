import sys
from dataclasses import dataclass
from types import ModuleType
from typing import Final

from fastapi import HTTPException
from litellm.exceptions import BudgetExceededError
from litellm.proxy._types import ProxyException, UserAPIKeyAuth
from litellm.proxy.auth import auth_exception_handler, user_api_key_auth
from litellm.router import Router
from pydantic import JsonValue
from starlette.requests import Request
from starlette.types import Scope

from .results import raised_view
from .wire import JSON_OBJECT, ROUTE, PostAnswer, PostScript, TokenView

PROXY_MODULE: Final = "litellm.proxy.proxy_server"


@dataclass
class EndUserRow:
    user_id: str


@dataclass
class ProjectRow:
    metadata: dict[str, JsonValue]
    project_alias: str


class Episode:
    def __init__(self, script: PostScript, token: UserAPIKeyAuth) -> None:
        self.script: Final = script
        self.token: Final = token
        self.calls: Final[list[str]] = []
        models = script.get("models")
        self.models: Final[list[str]] = [] if models is None else list(models)

    async def lookup_end_user(  # noqa: PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3637
        self,
        *,
        valid_token: UserAPIKeyAuth,
        route: str,
        parent_otel_span: JsonValue,
        prisma_client: JsonValue,
        user_api_key_cache: JsonValue,
        proxy_logging_obj: JsonValue,
    ) -> tuple[UserAPIKeyAuth, EndUserRow | None]:
        del valid_token, route, parent_otel_span, prisma_client
        del user_api_key_cache, proxy_logging_obj
        self.calls.append("lookup_end_user")
        row = self.script.get("end_user_row") is True
        return self.token, EndUserRow("eu-1") if row else None

    async def end_user_budget(
        self, *, end_user_obj: EndUserRow, route: str
    ) -> None:
        del end_user_obj, route
        self.calls.append("end_user_budget")
        if self.script.get("end_user_budget_exceeded") is True:
            raise BudgetExceededError(
                current_cost=10.0, max_budget=5.0, message="budget reached"
            )

    async def access(  # noqa: PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3699
        self,
        *,
        valid_token: UserAPIKeyAuth,
        request_data: dict[str, JsonValue],
        route: str,
        request: Request,
        llm_model_list: list[str] | None,
        llm_router: JsonValue,
    ) -> None:
        del valid_token, request_data, request, llm_model_list, llm_router
        self.calls.append(f"access:{route}")
        if self.script.get("access_denied") is not True:
            return
        raise HTTPException(status_code=403, detail="model not allowed")

    def model_from_request(
        self,
        *,
        request_data: dict[str, JsonValue],
        route: str,
        request: Request,
        llm_router: JsonValue,
        team_id: str | None,
    ) -> str | None:
        del request_data, route, request, llm_router, team_id
        self.calls.append("models")
        return self.models.pop(0) if self.models else None

    def is_zero(self, *, model: str | None, llm_router: JsonValue) -> bool:
        del model, llm_router
        self.calls.append("zero_cost")
        return self.script.get("free") is True

    async def key_budget(  # noqa: PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L417
        self,
        *,
        valid_token: UserAPIKeyAuth,
        model_max_budget_limiter: JsonValue,
        model_name: str,
        request_data: dict[str, JsonValue],
        request: Request,
        llm_model_list: list[str] | None,
        llm_router: JsonValue,
    ) -> None:
        del valid_token, model_max_budget_limiter, request_data, request
        del llm_model_list, llm_router
        self.calls.append(f"key_budget:{model_name}")

    async def read_user_budget(
        self,
        *,
        user_id: str | None,
        prisma_client: JsonValue,
        user_api_key_cache: JsonValue,
        parent_otel_span: JsonValue,
        proxy_logging_obj: JsonValue,
    ) -> dict[str, float] | None:
        del user_id, prisma_client, user_api_key_cache, parent_otel_span
        del proxy_logging_obj
        self.calls.append("user_budget")
        return self.script.get("user_budget")

    async def project(
        self,
        *,
        project_id: str,
        prisma_client: JsonValue,
        user_api_key_cache: JsonValue,
        proxy_logging_obj: JsonValue,
    ) -> ProjectRow | None:
        del prisma_client, user_api_key_cache, proxy_logging_obj
        found = self.script.get("project_row") is True
        self.calls.append(f"project:{project_id}")
        return ProjectRow({"team": "t1"}, "new") if found else None


class Limiter:
    def __init__(self, episode: Episode) -> None:
        self.episode: Final = episode

    async def is_user_within_model_budget(
        self, *, user_id: str, user_model_max_budget: dict[str, float], model: str
    ) -> bool:
        del user_model_max_budget
        self.episode.calls.append(f"user_model:{user_id}:{model}")
        return True

    async def is_end_user_within_model_budget(  # ast-grep-ignore: no-long-names
        self,
        *,
        end_user_id: str,
        end_user_model_max_budget: dict[str, float],
        model: str,
    ) -> bool:
        del end_user_model_max_budget, model
        self.episode.calls.append(f"end_user_model:{end_user_id}")
        return True


class ProxyServer(ModuleType):
    general_settings: dict[str, JsonValue]
    llm_model_list: list[str]
    llm_router: Router
    model_max_budget_limiter: Limiter
    prisma_client: JsonValue
    proxy_logging_obj: JsonValue
    user_api_key_cache: JsonValue


def install(episode: Episode, script: PostScript) -> None:
    proxy = ProxyServer(PROXY_MODULE)
    proxy.general_settings = {
        "custom_auth_run_common_checks": script.get("run_common_checks") is True
    }
    proxy.llm_model_list = []
    proxy.llm_router = Router(model_list=[])
    proxy.model_max_budget_limiter = Limiter(episode)
    proxy.prisma_client = None
    proxy.proxy_logging_obj = None
    proxy.user_api_key_cache = None
    sys.modules[PROXY_MODULE] = proxy
    auth = user_api_key_auth
    auth._lookup_end_user_and_apply_budget = episode.lookup_end_user  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3637
    auth._check_end_user_budget = episode.end_user_budget  # type: ignore[attr-defined, assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L1644
    auth._enforce_key_and_fallback_model_access = episode.access  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3699
    auth._get_model_from_request_context = episode.model_from_request  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L206
    auth._is_model_cost_zero = episode.is_zero  # type: ignore[attr-defined, assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L454
    auth._check_key_model_budget_with_fallback = episode.key_budget  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L417
    auth._read_user_model_max_budget = episode.read_user_budget  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L348
    auth.get_project_object = episode.project  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L6238


def build_token(script: PostScript) -> UserAPIKeyAuth:
    end_user_budget: dict[str, JsonValue] = {"gpt-4": 3.0}
    fields: dict[str, JsonValue] = {
        "token": script.get("token"),
        "user_id": script.get("user_id"),
        "end_user_id": "eu-1" if script.get("end_user_id") is True else None,
        "expires": script.get("expiry"),
        "end_user_model_max_budget": (
            end_user_budget
            if script.get("end_user_model_max_budget") is True
            else None
        ),
        "project_id": script.get("project_id"),
        "project_metadata": None,
        "project_alias": None,
    }
    if script.get("key_model_max_budget") is True:
        key_budget: dict[str, JsonValue] = {"gpt-4": 5.0}
        fields["model_max_budget"] = key_budget
    if script.get("project_id") is not None and script.get("start_metadata") is True:
        metadata: dict[str, JsonValue] = {"who": "keep"}
        fields["project_metadata"] = metadata
        fields["project_alias"] = "old"
    return UserAPIKeyAuth.model_validate(fields)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356


def token_view(token: UserAPIKeyAuth) -> TokenView:
    dumped = JSON_OBJECT.validate_json(token.model_dump_json())
    return TokenView(
        user_model_max_budget=dumped.get("user_model_max_budget"),
        project_metadata=dumped.get("project_metadata"),
        project_alias=dumped.get("project_alias"),
    )


async def post_script(script: PostScript | None) -> PostAnswer:
    settings = PostScript() if script is None else script
    token = build_token(settings)
    if settings.get("post_enabled") is not True:
        return PostAnswer(calls=[], token=token_view(token), raised=None)
    episode = Episode(settings, token)
    install(episode, settings)
    scope: Scope = {"type": "http", "method": "POST", "path": ROUTE, "headers": []}
    request = Request(scope=scope)
    try:
        result = await user_api_key_auth._run_post_custom_auth_checks(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3769
            valid_token=token,
            request=request,
            request_data={},
            route=ROUTE,
            parent_otel_span=None,
        )
    except (HTTPException, ProxyException, BudgetExceededError) as raised:  # type: ignore[misc]  # pyright: ignore[reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        exception = auth_exception_handler._as_proxy_exception(raised)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47
        return PostAnswer(
            calls=episode.calls, token=token_view(token), raised=raised_view(exception)
        )
    return PostAnswer(calls=episode.calls, token=token_view(result), raised=None)
