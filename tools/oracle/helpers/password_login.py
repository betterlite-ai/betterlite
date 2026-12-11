import asyncio
import logging
import os
import time
from datetime import datetime
from pathlib import Path

import litellm
from litellm.proxy._types import ProxyException
from litellm.proxy.auth import login_utils
from litellm.proxy.auth.login_throttle import LoginThrottle
from pydantic import JsonValue, TypeAdapter

from b10118 import FixedClock, decode

__path__ = [str(Path(__file__).with_suffix(""))]

from password_login.effects import (
    Client,
    Effects,
    Failure,
    FixtureError,
    Input,
    LocalStore,
    Observation,
    Settings,
    Warnings,
)
from password_login.wiring import collaborators


class Clock:
    def __init__(self) -> None:
        self.now = 0.0

    def __call__(self) -> float:
        return self.now


async def authenticate(value: Input, effects: Effects, warnings: Warnings) -> JsonValue:
    counters = LocalStore(blocked=False)
    blocks = LocalStore(blocked=value["blocked"])
    throttle = LoginThrottle(
        client_ip="fixture", source_limit=None, user_limit=5, window_seconds=60,
        block_seconds=60, counters=counters, blocks=blocks,
    )
    if value["previous_failure"]:
        await throttle.record_failure(value["username"])
    client = Client(effects)
    settings = TypeAdapter(Settings).validate_json(value["config"])
    failure: Failure | None = None
    result: login_utils.LoginResult | None = None
    try:
        result = await login_utils.authenticate_user(
            value["username"], value["password"], value["master"],
            client if value["db_client"] else None, throttle, settings["general_settings"],
        )
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325-L4336
        failure = {
            "status": error.code, "param": error.param,
            "error_type": error.type, "code": error.code,
        }
    except FixtureError:
        failure = {"status": "500", "param": None, "error_type": "failure", "code": "500"}
    observation: Observation = {
        "warnings": warnings.messages, "cookie": None, "result": None,
        "error": failure, "effects": effects.events, "failed_counter": bool(counters.values),
    }
    if result is not None:
        token = login_utils.create_ui_token_object(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L501-L530
            result, dict(settings["general_settings"]), premium_user=False,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L501-L530
        )
        master = value["master"]
        if master is None:
            raise ValueError("a successful login must have a master key")
        observation["cookie"] = decode(login_utils.encode_ui_session_jwt(token, master), master)
        observation["result"] = {
            "user_id": result.user_id, "key": result.key, "user_email": result.user_email,
            "user_role": result.user_role, "login_method": result.login_method,
            "password_reset_required": result.password_reset_required,
        }
    return TypeAdapter(JsonValue).validate_python(observation)


def run(input_value: Input) -> JsonValue:
    effects = Effects(input_value)
    warnings = Warnings()
    logger = logging.getLogger("LiteLLM Proxy")
    logger.addHandler(warnings)
    previous_env = dict(os.environ)
    previous_time = time.time
    previous_budget = litellm.max_ui_session_budget
    previous_moment = FixedClock.moment
    FixedClock.moment = datetime.fromisoformat(input_value["now"])
    os.environ.clear()
    os.environ.update(input_value["env"])
    if input_value["sso_ready"]:
        os.environ.update({"GOOGLE_CLIENT_ID": "fixture", "GOOGLE_CLIENT_SECRET": "fixture"})
    time.time = Clock()
    litellm.max_ui_session_budget = 1.0
    try:
        with collaborators(effects):
            return asyncio.run(authenticate(input_value, effects, warnings))
    finally:
        FixedClock.moment = previous_moment
        logger.removeHandler(warnings)
        os.environ.clear()
        os.environ.update(previous_env)
        time.time = previous_time
        litellm.max_ui_session_budget = previous_budget
