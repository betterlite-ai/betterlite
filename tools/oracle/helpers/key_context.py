import asyncio
import contextlib
import io
from datetime import datetime
from typing import Final, Literal, NotRequired, TypedDict

import litellm
from litellm.exceptions import BudgetExceededError
from litellm.models.budget import LiteLLM_BudgetTable
from litellm.models.end_user import LiteLLM_EndUserTable
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy._types import LitellmUserRoles, ProxyException, UserAPIKeyAuth
from litellm.proxy.auth import auth_exception_handler, user_api_key_auth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from pydantic import JsonValue, TypeAdapter

ROUTE: Final = "/v1/chat/completions"
ORACLE_KEY: Final = "sk-oracle"
START_TIME: Final[datetime] = datetime.fromisoformat("2026-01-01T00:00:00+00:00")
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)
END_USER: Final[TypeAdapter[LiteLLM_EndUserTable]] = TypeAdapter(LiteLLM_EndUserTable)
BUDGET: Final[TypeAdapter[LiteLLM_BudgetTable]] = TypeAdapter(LiteLLM_BudgetTable)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)


class Failure(TypedDict):
    model: str
    type: str
    param: str | None
    code: str


class Check(TypedDict):
    scenario: str
    function: Literal["assemble", "end_user", "model"]
    route: NotRequired[str]
    role: NotRequired[str]
    token: NotRequired[dict[str, JsonValue]]
    user: NotRequired[dict[str, JsonValue]]
    end_user_row: NotRequired[dict[str, JsonValue]]
    default_budget: NotRequired[dict[str, JsonValue]]
    end_user_error: NotRequired[Literal["budget", "other"]]
    default_error: NotRequired[Literal["budget", "other"]]
    max_end_user_budget_id: NotRequired[str]
    body: NotRequired[dict[str, JsonValue]]
    primary: NotRequired[str]
    deny: NotRequired[Failure]
    probe_error: NotRequired[Failure]


class Input(TypedDict):
    checks: list[Check]


class CheckView(TypedDict):
    scenario: str
    calls: list[str]
    token: JsonValue
    end_user_present: bool | None
    body_model: str | None
    error: JsonValue


class Hook:
    def __init__(self, calls: list[str]) -> None:
        self.calls = calls

    async def __call__(
        self, *, call_type: str, start_time: datetime = START_TIME, **_: JsonValue
    ) -> None:
        self.calls.append(f"hook:{call_type}:{int(start_time.timestamp())}")


class Rewriter:
    def __init__(self, calls: list[str], label: str, name: str) -> None:
        self.calls = calls
        self.label = label
        self.name = name

    async def __call__(self, request_data: dict[str, JsonValue], *_args: JsonValue) -> None:
        self.calls.append(self.label)
        request_data["model"] = self.name


class Primary:
    def __init__(self, name: str | None) -> None:
        self.name = name

    def __call__(self, *_args: JsonValue, **_kwargs: JsonValue) -> str | None:
        return self.name


class Guard:
    def __init__(
        self, calls: list[str], verb: str, failure: Failure | None, message: str
    ) -> None:
        self.calls = calls
        self.verb = verb
        self.failure = failure
        self.message = message

    async def __call__(self, model: str, *_args: JsonValue, **_kwargs: JsonValue) -> None:
        self.calls.append(f"{self.verb}:{model}")
        if self.failure is not None and self.failure["model"] == model:
            raise ProxyException(
                message=self.message.format(model=model),
                type=self.failure["type"],
                param=self.failure["param"],
                code=self.failure["code"],
            )


class Rows:
    def __init__(self, check: Check, calls: list[str]) -> None:
        row = check.get("end_user_row")
        budget = check.get("default_budget")
        self.row = None if row is None else END_USER.validate_python(row)
        self.budget = None if budget is None else BUDGET.validate_python(budget)
        self.failures = (check.get("end_user_error"), check.get("default_error"))
        self.calls = calls

    async def end_user(
        self,
        end_user_id: str | None = None,
        *,
        token_end_user_max_budget: float | None = None,
        key_end_user_budget_id: str | None = None,
        **_: JsonValue,
    ) -> LiteLLM_EndUserTable | None:
        budget = "-" if token_end_user_max_budget is None else f"{token_end_user_max_budget:g}"
        self.calls.append(f"end_user:{mark(end_user_id)}:{mark(key_end_user_budget_id)}:{budget}")
        fail(self.failures[0], "the end-user read failed")
        return self.row

    async def default_budget(
        self, *, key_end_user_budget_id: str | None = None, **_: JsonValue
    ) -> LiteLLM_BudgetTable | None:
        self.calls.append(f"default_budget:{mark(key_end_user_budget_id)}")
        fail(self.failures[1], "the default-budget read failed")
        return self.budget


def mark(value: str | None) -> str:
    if value is None:
        return "-"
    return value


def fail(kind: Literal["budget", "other"] | None, message: str) -> None:
    if kind == "budget":
        raise BudgetExceededError(current_cost=0.0, max_budget=1.0)
    if kind == "other":
        raise RuntimeError(message)


def decimal_text(value: float | None) -> str | None:
    if value is None:
        return None
    return f"{value:g}"


def case_route(check: Check) -> str:
    route = check.get("route")
    return ROUTE if route is None else route


def exception_view(exception: ProxyException) -> JsonValue:
    fields: dict[str, JsonValue] = {
        "type": exception.type,
        "param": exception.param,
        "code": exception.code,
    }
    return fields


def token_view(token: UserAPIKeyAuth) -> dict[str, JsonValue]:
    model_budget = token.user_model_max_budget
    return {
        "api_key_present": token.api_key is not None,
        "user_role": None if token.user_role is None else token.user_role.value,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3362
        "user_email": token.user_email,
        "user_tpm_limit": token.user_tpm_limit,
        "user_rpm_limit": token.user_rpm_limit,
        "user_spend": decimal_text(token.user_spend),
        "user_max_budget": decimal_text(token.user_max_budget),
        "user_model_max_budget": (
            None if model_budget is None else JSON.validate_python(model_budget)
        ),
        "end_user_id": token.end_user_id,
        "end_user_tpm_limit": token.end_user_tpm_limit,
        "end_user_rpm_limit": token.end_user_rpm_limit,
        "end_user_tpd_limit": token.end_user_tpd_limit,
        "end_user_max_budget": decimal_text(token.end_user_max_budget),
        "end_user_model_max_budget": None if token.end_user_model_max_budget is None else JSON.validate_python(token.end_user_model_max_budget),  # type: ignore[misc]  # noqa: E501  # pyright: ignore[reportUnknownArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3315
        "allowed_model_region": token.allowed_model_region,
    }


def view(
    check: Check,
    calls: list[str],
    *,
    token: JsonValue = None,
    end_user_present: bool | None = None,
    error: JsonValue = None,
) -> CheckView:
    return {
        "scenario": check["scenario"],
        "calls": list(calls),
        "token": token,
        "end_user_present": end_user_present,
        "body_model": None,
        "error": error,
    }


async def assembled(check: Check, calls: list[str]) -> UserAPIKeyAuth:
    given_user = check.get("user")
    user = None if given_user is None else USER.validate_python(given_user)
    given_role = check.get("role")
    role = None if given_role is None else LitellmUserRoles(given_role)
    given_token = check.get("token")
    logger = user_api_key_auth.user_api_key_service_logger_obj
    logger.async_service_success_hook = Hook(calls)  # type: ignore[method-assign, assignment]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/_service_logger.py#L213
    token = await user_api_key_auth._return_user_api_key_auth_obj(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3532
        user_obj=user,
        api_key=ORACLE_KEY,
        parent_otel_span=None,
        valid_token_dict={} if given_token is None else dict(given_token),  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3536
        route=case_route(check),
        start_time=START_TIME,
        user_role=role,
    )
    await asyncio.sleep(0)
    return token


async def end_user_answer(check: Check, calls: list[str], token: UserAPIKeyAuth) -> CheckView:
    rows = Rows(check, calls)
    user_api_key_auth.get_end_user_object = rows.end_user  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L1876
    user_api_key_auth.resolve_default_end_user_budget = rows.default_budget  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L1567
    litellm.max_end_user_budget_id = check.get("max_end_user_budget_id")
    try:
        pair: tuple[UserAPIKeyAuth, LiteLLM_EndUserTable | None] = await user_api_key_auth._lookup_end_user_and_apply_budget(  # type: ignore[misc]  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3637
            valid_token=token,
            route=case_route(check),
            parent_otel_span=None,
            prisma_client=None,
            user_api_key_cache=UserApiKeyCache(),
            proxy_logging_obj=None,
        )
    except BudgetExceededError as exceeded:
        denial = auth_exception_handler._as_proxy_exception(exceeded)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47-L80
        return view(check, calls, error=exception_view(denial))
    token, found = pair
    return view(check, calls, token=token_view(token), end_user_present=found is not None)


async def model_answer(check: Check, calls: list[str], token: UserAPIKeyAuth) -> CheckView:
    given_body = check.get("body")
    body: dict[str, JsonValue] = {} if given_body is None else dict(given_body)
    user_api_key_auth._normalize_claude_model = Rewriter(calls, "normalize", "normalized")  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L230
    user_api_key_auth._resolve_router_settings_model_group_alias = Rewriter(calls, "alias", "aliased")  # type: ignore[assignment]  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L258
    user_api_key_auth._get_model_from_request_context = Primary(check.get("primary"))  # type: ignore[assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L206
    user_api_key_auth.can_key_call_model = Guard(calls, "authorize", check.get("deny"), "model {model} not allowed")  # type: ignore[attr-defined, assignment]  # noqa: E501  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L4957
    user_api_key_auth.is_valid_fallback_model = Guard(calls, "probe", check.get("probe_error"), "model {model} is unavailable")  # type: ignore[attr-defined, assignment]  # noqa: E501  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L5429
    try:
        await user_api_key_auth._enforce_key_and_fallback_model_access(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3699
            valid_token=token,
            request_data=body,
            route=case_route(check),
            request=None,
            llm_model_list=None,
            llm_router=None,
        )
    except ProxyException as denied:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return view(check, calls, error=exception_view(denied))
    result = view(check, calls, token=token_view(token))
    result["body_model"] = TEXT.validate_python(body.get("model"))
    return result


async def answer_check(check: Check) -> CheckView:
    calls: list[str] = []
    token = await assembled(check, calls)
    if check["function"] == "end_user":
        return await end_user_answer(check, calls, token)
    if check["function"] == "model":
        return await model_answer(check, calls, token)
    return view(check, calls, token=token_view(token))


def run(input_value: Input) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        answers = [asyncio.run(answer_check(check)) for check in input_value["checks"]]
    return JSON.validate_python(answers)
