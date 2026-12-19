import asyncio
import json
import os
import sys
from contextlib import redirect_stdout
from typing import Final, TypeAlias, cast

import litellm
from fastapi import HTTPException
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.constants import MINIMUM_CUSTOM_KEY_LENGTH
from litellm.proxy import proxy_server
from litellm.proxy._types import (
    LiteLLM_BudgetTable,
    LiteLLM_EndUserTable,
    LiteLLM_TeamMembership,
    LiteLLM_TeamTableCachedObj,
    LiteLLM_UserTable,
    ProxyException,
    UserAPIKeyAuth,
)
from litellm.proxy.auth import user_api_key_auth
from litellm.proxy.auth.auth_utils import hash_token
from litellm.proxy.common_utils.encrypt_decrypt_utils import encrypt_bearer_token
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.utils import PrismaClient, ProxyLogging
from pydantic import JsonValue, TypeAdapter
from starlette.datastructures import URL, Headers
from starlette.exceptions import WebSocketException
from starlette.types import Scope
from starlette.websockets import WebSocket
from typing_extensions import TypedDict

Row: TypeAlias = dict[str, JsonValue]
JSON_OBJECT: Final[TypeAdapter[Row]] = TypeAdapter(Row)
UI_LOGIN_ENV: Final = "EXPERIMENTAL_UI_LOGIN"
UI_BLOB_PREFIX: Final = "litellm_login_"


class EndUserRow(TypedDict):
    user_id: str


class TeamRow(TypedDict):
    team_id: str


class UserRow(TypedDict):
    user_id: str


class MembershipRow(TypedDict):
    user_id: str
    team_id: str


class Scenario(TypedDict):
    presented: str
    master_key: str | None
    ui_login: bool | None
    database: bool
    max_end_user_budget_id: str | None
    token: Row | None
    blob_token: Row | None
    end_user: EndUserRow | None
    default_budget: Row | None
    end_user_budget_error: Row | None
    team: TeamRow | None
    user: UserRow | None
    membership: MembershipRow | None
    refreshed_token: Row | None
    user_header: str | None
    model: str
    now: str


class Input(TypedDict):
    minimum_custom_key_length: int
    scenarios: list[Scenario]


class Database:
    async def get_data(self, token: str, table_name: str, **_kwargs: JsonValue) -> JsonValue:
        del token, table_name, _kwargs
        return None


class Socket:
    def __init__(self, scope: Scope) -> None:
        self.scope = scope
        self.headers = Headers(scope=scope)
        self.url = URL(scope=scope)
        self.close_code: int | None = None

    async def close(self, code: int = 1000, reason: str | None = None) -> None:
        del reason
        self.close_code = code


def allowed(result: UserAPIKeyAuth) -> JsonValue:
    view = JSON_OBJECT.validate_json(result.model_dump_json())
    return {
        "outcome": "allowed",
        "user_role": view.get("user_role"),
        "via_virtual_key": result.via_virtual_key,
        "end_user_id": view.get("end_user_id"),
        "end_user_tpm_limit": view.get("end_user_tpm_limit"),
        "end_user_rpm_limit": view.get("end_user_rpm_limit"),
        "end_user_tpd_limit": view.get("end_user_tpd_limit"),
        "end_user_max_budget": view.get("end_user_max_budget"),
        "allowed_model_region": view.get("allowed_model_region"),
        "has_end_user_object_permission": result.end_user_object_permission is not None,
        "team_alias": view.get("team_alias"),
        "team_models": view.get("team_models"),
        "team_blocked": view.get("team_blocked"),
        "team_spend": view.get("team_spend"),
        "team_max_budget": view.get("team_max_budget"),
        "team_tpm_limit": view.get("team_tpm_limit"),
    }


def denied(error: ProxyException) -> JsonValue:
    return {
        "outcome": "denied",
        "error": {
            "type": error.type,
            "param": error.param,
            "code": error.code,
            "message": error.message,
        },
    }


def context_error(error: BaseException) -> ProxyException:
    match error.__context__:
        case ProxyException() as proxy:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
            return proxy
        case None | BaseException():
            raise ValueError("the rejected request carries no ProxyException")


async def seed_cache(cache: UserApiKeyCache, scenario: Scenario) -> None:
    presented = scenario["presented"]
    token = scenario["token"]
    if token is not None:
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=hash_token(presented),  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L278
            value=token,
            model_type=UserAPIKeyAuth,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
            ttl=600,
        )
    end_user = scenario["end_user"]
    if end_user is not None:
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=f"end_user_id:{end_user['user_id']}",
            value=end_user,
            model_type=LiteLLM_EndUserTable,
            ttl=600,
        )
    default_budget = scenario["default_budget"]
    budget_id = scenario["max_end_user_budget_id"]
    if default_budget is not None and budget_id is not None:
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=f"default_end_user_budget:{budget_id}",
            value=default_budget,
            model_type=LiteLLM_BudgetTable,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/budget.py#L16
            ttl=600,
        )
    team = scenario["team"]
    if team is not None:
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=f"team_id:{team['team_id']}",
            value=team,
            model_type=LiteLLM_TeamTableCachedObj,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L2771-L2789
            ttl=600,
        )
    user = scenario["user"]
    if user is not None:
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=user["user_id"],
            value=user,
            model_type=LiteLLM_UserTable,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/user.py#L19
            ttl=600,
        )
    membership = scenario["membership"]
    if membership is not None:
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=f"team_membership:{membership['user_id']}:{membership['team_id']}",
            value=membership,
            model_type=LiteLLM_TeamMembership,
            ttl=600,
        )


async def observe(scenario: Scenario) -> JsonValue:
    cache = UserApiKeyCache(in_memory_cache=InMemoryCache())
    logging_obj = ProxyLogging(user_api_key_cache=cache)
    proxy_server.master_key = scenario["master_key"]
    proxy_server.general_settings = {"disable_budget_reservation": True}
    proxy_server.prisma_client = (
        cast(PrismaClient, Database())  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/utils.py#L4395-L4400
        if scenario["database"]
        else None
    )
    proxy_server.user_api_key_cache = cache
    proxy_server.proxy_logging_obj = logging_obj
    litellm.max_budget = 0.0
    litellm.max_end_user_budget_id = scenario["max_end_user_budget_id"]
    litellm.validate_end_user_id_in_db = False
    if scenario["ui_login"] is None:
        os.environ.pop(UI_LOGIN_ENV, None)
    else:
        os.environ[UI_LOGIN_ENV] = "true" if scenario["ui_login"] else "false"

    await seed_cache(cache, scenario)
    presented = scenario["presented"]
    blob_token = scenario["blob_token"]
    # LiteLLM never decrypts a blob for an sk- key, so the blob only feeds the Rust port
    if blob_token is not None and not presented.startswith("sk-"):
        presented = encrypt_bearer_token(json.dumps(blob_token), prefix=UI_BLOB_PREFIX)

    headers = [(b"authorization", f"Bearer {presented}".encode())]
    user_header = scenario["user_header"]
    if user_header is not None:
        headers.append((b"x-litellm-end-user-id", user_header.encode()))
    scope: Scope = {
        "type": "websocket",
        "path": "/v1/chat/completions",
        "headers": headers,
        "query_string": b"",
    }
    socket = Socket(scope)
    try:
        result = await user_api_key_auth.user_api_key_auth_websocket_for_model(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L644-L707
            websocket=cast(WebSocket, socket),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L648
            model=scenario["model"],
        )
    except WebSocketException as error:
        return denied(context_error(error))
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L644-L707
        return denied(context_error(error))
    return allowed(result)


def run(input_value: Input) -> JsonValue:
    if input_value["minimum_custom_key_length"] != MINIMUM_CUSTOM_KEY_LENGTH:
        raise ValueError(
            "the case env and the helper input disagree on MINIMUM_CUSTOM_KEY_LENGTH"
        )
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with redirect_stdout(sys.stderr):
        answers = [asyncio.run(observe(scenario)) for scenario in input_value["scenarios"]]
    return {"scenarios": answers}
