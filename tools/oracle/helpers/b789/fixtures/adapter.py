import asyncio
import time
from collections.abc import Callable
from functools import partial
from typing import Final, Literal, Protocol, TypedDict, cast

from fastapi import HTTPException, Response
from litellm.proxy._types import (
    ChangePasswordRequest,
    ProxyErrorTypes,
    ProxyException,
    UserAPIKeyAuth,
)
from litellm.proxy.management_endpoints import password_endpoints, session_endpoints
from pydantic import JsonValue, TypeAdapter, ValidationError

JSON: Final = TypeAdapter(JsonValue)
DETAIL: Final = TypeAdapter(dict[str, JsonValue])

Failure = Literal["read", "write", "archive", "delete", "cache"]
Function = Literal["change_password", "revoke", "logout"]


class Caller(TypedDict):
    user_id: str | None
    team_id: str | None
    token: str | None
    metadata: JsonValue


class SessionSeed(TypedDict):
    token: str | None
    user_id: str
    team_id: str


class Step(TypedDict):
    function: Function
    database: bool
    caller: Caller
    current_password: str
    new_password: str
    stored_password: str | None
    general_settings: dict[str, JsonValue]
    breached: bool
    keep_hashed_token: str | None
    changed_by: str | None
    failures: list[Failure]


class Input(TypedDict):
    now: int
    sessions: list[SessionSeed]
    steps: list[Step]


class Scenario(Protocol):
    def prepare(self, step: Step) -> None: ...

    @property
    def effects(self) -> list[str]: ...


class World(Protocol):
    def build(self, sessions: list[SessionSeed], error: type[RuntimeError]) -> Scenario: ...


Auth = Callable[[Caller], UserAPIKeyAuth]


class InjectedError(RuntimeError):
    pass


def detail_answer(function: str, error: HTTPException) -> JsonValue:
    raw = cast(JsonValue, error.detail)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/password_endpoints.py#L52-L54
    detail = DETAIL.validate_python(raw)
    return JSON.validate_python(
        {"function": function, "status": error.status_code, "body": {"detail": detail}}
    )


def proxy_answer(function: str, error: ProxyException) -> JsonValue:
    status = int(error.code) if error.code.isdigit() else 500
    body = {
        "error": {
            "message": error.message,
            "type": ProxyErrorTypes(error.type).value,
            "param": error.param,
            "code": error.code,
        }
    }
    return JSON.validate_python({"function": function, "status": status, "body": body})


def internal_answer(function: str) -> JsonValue:
    body = {"error": {"message": "Internal server error", "type": "internal_server_error"}}
    return JSON.validate_python({"function": function, "status": 500, "body": body})


def change_answer(step: Step, auth: Auth) -> JsonValue:
    request = ChangePasswordRequest(
        current_password=step["current_password"],
        new_password=step["new_password"],
    )
    try:
        answer = asyncio.run(
            password_endpoints.change_password(
                data=request,
                user_api_key_dict=auth(step["caller"]),
                hibp_client=password_endpoints.get_hibp_client(),
            )
        )
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/password_endpoints.py#L100-L103
        return detail_answer("change_password", error)
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/password_policy.py#L102-L107
        return proxy_answer("change_password", error)
    except (ValidationError, InjectedError):
        return internal_answer("change_password")
    return JSON.validate_python(
        {
            "function": "change_password",
            "status": 200,
            "body": {"user_id": answer.user_id, "message": answer.message},
        }
    )


def logout_answer(step: Step, auth: Auth) -> JsonValue:
    response = Response()
    try:
        answer = asyncio.run(session_endpoints.session_logout(response, auth(step["caller"])))
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/session_endpoints.py#L134-L138
        return detail_answer("logout", error)
    except InjectedError:
        return internal_answer("logout")
    cookie = response.headers["set-cookie"]
    return JSON.validate_python(
        {
            "function": "logout",
            "status": 200,
            "body": {"message": answer.message},
            "set_cookie": cookie,
        }
    )


def revoke_answer(step: Step, auth: Auth) -> JsonValue:
    user_id = step["caller"]["user_id"]
    revoked = asyncio.run(
        session_endpoints.revoke_ui_session_keys(
            user_id="" if user_id is None else user_id,
            user_api_key_dict=auth(step["caller"]),
            keep_hashed_token=step["keep_hashed_token"],
            litellm_changed_by=step["changed_by"],
        )
    )
    return JSON.validate_python({"function": "revoke", "revoked": revoked})


def step_answer(scenario: Scenario, step: Step, auth: Auth) -> JsonValue:
    scenario.prepare(step)
    function = step["function"]
    if function == "change_password":
        return change_answer(step, auth)
    if function == "revoke":
        return revoke_answer(step, auth)
    return logout_answer(step, auth)


def run_input(input_value: Input, world: World, auth: Auth) -> JsonValue:
    scenario = world.build(input_value["sessions"], InjectedError)
    # Starlette's delete_cookie expires the cookie at the request clock, so the case pins it.
    clock = time.time
    time.time = partial(float, input_value["now"])
    try:
        answers = [step_answer(scenario, step, auth) for step in input_value["steps"]]
    finally:
        time.time = clock
    return JSON.validate_python({"answers": answers, "effects": scenario.effects})
