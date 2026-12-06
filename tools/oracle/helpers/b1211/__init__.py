import asyncio
import os
import sys
from collections.abc import Awaitable, Callable
from typing import Final, cast

import litellm
from fastapi import HTTPException
from litellm.proxy._types import LitellmUserRoles, ProxyException, UserAPIKeyAuth
from litellm.proxy.common_utils import callback_utils
from litellm.proxy.management_endpoints import team_callback_endpoints as endpoints
from pydantic import BaseModel, JsonValue, TypeAdapter

from .fakes import (
    ErrorOut,
    FakePrisma,
    FakeTable,
    Input,
    PROXY_MODULE,
    ProxyServer,
    Recorder,
    Step,
    StepResult,
    install_fakes,
    team_model,
)

SALT_KEY_ENV: Final = "LITELLM_SALT_KEY"
SALT_KEY: Final = "b1211-salt"
ENCRYPTED_PREFIX: Final = "litellm_enc::"

JSON: Final = TypeAdapter(JsonValue)
DECRYPT = cast("Callable[[JsonValue], JsonValue]", callback_utils.decrypt_callback_vars)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/callback_utils.py#L729
DISABLE = cast("Callable[..., Awaitable[JsonValue]]", endpoints.disable_team_logging)  # type: ignore[misc, explicit-any]  # pyright: ignore[reportAny, reportUnknownArgumentType, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L586
GET_CALLBACKS = cast("Callable[..., Awaitable[JsonValue]]", endpoints.get_team_callbacks)  # type: ignore[misc, explicit-any]  # pyright: ignore[reportAny, reportUnknownArgumentType, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L725


class RaisedHttp(BaseModel):
    status_code: int
    detail: dict[str, str] | str


# the ProxyException envelope LiteLLM raises past the route
class RaisedProxy(BaseModel):
    message: str
    type: str
    param: str | None
    code: str


def role_of(step: Step) -> LitellmUserRoles | None:
    role = step["caller"]["user_role"]
    if role is None:
        return None
    return LitellmUserRoles(role)


async def call_endpoint(step: Step, caller: UserAPIKeyAuth) -> JsonValue:
    if step["function"] == "disable":
        return await DISABLE(
            None,
            step["team_id"],
            user_api_key_dict=caller,
            litellm_changed_by=step["changed_by"],
        )
    return await GET_CALLBACKS(None, step["team_id"], user_api_key_dict=caller)


def written_view(recorder: Recorder) -> tuple[JsonValue, bool]:
    if not recorder.written:
        return None, False
    raw = recorder.written[0]
    decrypted = JSON.validate_python(DECRYPT(JSON.validate_json(raw)))
    return decrypted, ENCRYPTED_PREFIX in raw


def step_result(recorder: Recorder, value: JsonValue, error: ErrorOut | None) -> StepResult:
    written, encrypted = written_view(recorder)
    return {
        "value": value,
        "error": error,
        "written": written,
        "written_encrypted": encrypted,
        "wrote": bool(recorder.written),
        "refreshed": recorder.refreshed > 0,
    }


def run_step(step: Step, proxy: ProxyServer) -> StepResult:
    recorder = Recorder()
    team = team_model(step)
    table = FakeTable(
        step["team"], recorder, step["update_failure"], missing=step["update_missing"]
    )
    proxy.prisma_client = FakePrisma(team, step["find_failure"]) if step["database"] else None
    proxy.proxy_logging_obj = None
    proxy.user_api_key_cache = None
    install_fakes(step, recorder, table)
    caller = UserAPIKeyAuth(
        user_id=step["caller"]["user_id"],
        user_role=role_of(step),
        api_key=step["caller"]["api_key"],
    )
    try:
        value = asyncio.run(call_endpoint(step, caller))
    except HTTPException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L701-L707
        view = RaisedHttp.model_validate(raised, from_attributes=True)
        detail: ErrorOut = {
            "kind": "detail",
            "status": view.status_code,
            "detail": JSON.validate_python(view.detail),
            "message": None,
            "error_type": None,
            "param": None,
            "code": None,
        }
        return step_result(recorder, None, detail)
    except ProxyException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        proxy_view = RaisedProxy.model_validate(raised, from_attributes=True)
        envelope: ErrorOut = {
            "kind": "proxy",
            "status": int(proxy_view.code),
            "detail": None,
            "message": proxy_view.message,
            "error_type": proxy_view.type,
            "param": proxy_view.param,
            "code": proxy_view.code,
        }
        return step_result(recorder, None, envelope)
    return step_result(recorder, value, None)


def run(input_value: Input) -> list[StepResult]:
    proxy = ProxyServer(PROXY_MODULE)
    saved_proxy = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = proxy
    os.environ[SALT_KEY_ENV] = SALT_KEY
    litellm.store_audit_logs = False
    try:
        return [run_step(step, proxy) for step in input_value["steps"]]
    finally:
        litellm.store_audit_logs = None
        del os.environ[SALT_KEY_ENV]
        if saved_proxy is None:
            del sys.modules[PROXY_MODULE]
        else:
            sys.modules[PROXY_MODULE] = saved_proxy
