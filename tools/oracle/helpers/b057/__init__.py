import asyncio
import os
from collections.abc import Awaitable
from typing import Final, Protocol, cast

import litellm
from fastapi import HTTPException
from litellm.proxy._types import (
    AddTeamCallback,
    LitellmUserRoles,
    ProxyException,
    TeamCallbackDeleteResponse,
    UserAPIKeyAuth,
)
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import team_callback_endpoints
from pydantic import JsonValue

from .world import (
    ENCRYPTED_PREFIX,
    JSON,
    PROXY,
    SALT_KEY,
    AddReply,
    Answer,
    BrokenCache,
    Call,
    Caller,
    FakePrisma,
    FakeUserTable,
    Input,
    ProxyFields,
    TeamTable,
    table_for,
    user_for,
)


class Added(Protocol):
    def __call__(
        self,
        data: AddTeamCallback,
        http_request: None,
        team_id: str,
        user_api_key_dict: UserAPIKeyAuth,
        litellm_changed_by: str | None,
    ) -> Awaitable[AddReply]: ...


class Deleted(Protocol):
    def __call__(
        self,
        http_request: None,
        team_id: str,
        callback_name: str,
        user_api_key_dict: UserAPIKeyAuth,
        litellm_changed_by: str | None,
    ) -> Awaitable[TeamCallbackDeleteResponse]: ...


ADD: Final[Added] = cast(Added, team_callback_endpoints.add_team_callbacks)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L258
DELETE: Final[Deleted] = cast(Deleted, team_callback_endpoints.delete_team_callback)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L442


def caller_of(caller: Caller) -> UserAPIKeyAuth:
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=LitellmUserRoles(caller["user_role"]),
    )


def callback_of(call: Call) -> AddTeamCallback:
    callback = call["callback"]
    return AddTeamCallback(
        callback_name=callback["callback_name"],
        callback_type=callback["callback_type"],
        callback_vars=callback["callback_vars"],
    )


def normalized(value: JsonValue) -> JsonValue:
    match value:
        case dict():
            items: dict[str, JsonValue] = value
            return {key: normalized(item) for key, item in items.items()}
        case list():
            return [normalized(item) for item in value]
        case str() if value.startswith(ENCRYPTED_PREFIX):
            return "<encrypted>"
        case None | bool() | int() | float() | str():
            return value


def metadata_of(table: TeamTable, call: Call) -> JsonValue:
    row = table.find(call["team_id"])
    if row is None:
        return None
    return normalized(row.metadata)


def logging_of(metadata: JsonValue) -> JsonValue:
    match metadata:
        case dict():
            fields: dict[str, JsonValue] = metadata
            return normalized(fields.get("logging"))
        case None | bool() | int() | float() | str() | list():
            return None


def http_answer(error: HTTPException, metadata: JsonValue) -> Answer:
    detail = cast(JsonValue, error.detail)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L228
    return {"status": error.status_code, "body": {"detail": detail}, "metadata": metadata}


def proxy_answer(error: ProxyException, metadata: JsonValue) -> Answer:
    fields: ProxyFields = {
        "message": str.__str__(error.message),
        # a str-mixin ProxyErrorTypes member writes its value, not its Python name
        "type": str.__str__(error.type),
        "param": str(error.param),
        "code": str(error.code),
    }
    encoded: JsonValue = JSON.validate_python(fields)
    body: JsonValue = {"error": encoded}
    return {"status": int(error.code), "body": body, "metadata": metadata}


async def invoke(call: Call, table: TeamTable) -> Answer:
    caller = caller_of(call["caller"])
    try:
        if call["operation"] == "add":
            added = await ADD(
                data=callback_of(call),
                http_request=None,
                team_id=call["team_id"],
                user_api_key_dict=caller,
                litellm_changed_by=call["litellm_changed_by"],
            )
            metadata = metadata_of(table, call)
            return {
                "status": 200,
                "body": {
                    "status": added["status"],
                    "data": {
                        "team_id": call["team_id"],
                        "logging": logging_of(metadata),
                    },
                },
                "metadata": metadata,
            }
        deleted = await DELETE(
            http_request=None,
            team_id=call["team_id"],
            callback_name=call["callback"]["callback_name"],
            user_api_key_dict=caller,
            litellm_changed_by=call["litellm_changed_by"],
        )
        return {
            "status": 200,
            "body": {
                "status": deleted.status,
                "message": deleted.message,
                "data": {
                    "team_id": deleted.data.team_id,
                    "success_callbacks": list(deleted.data.success_callbacks),
                    "failure_callbacks": list(deleted.data.failure_callbacks),
                },
            },
            "metadata": metadata_of(table, call),
        }
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L319
        return http_answer(error, metadata_of(table, call))
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_callback_endpoints.py#L375
        return proxy_answer(error, metadata_of(table, call))


def answer_for(call: Call) -> Answer:
    os.environ["LITELLM_SALT_KEY"] = SALT_KEY
    litellm.store_audit_logs = False
    table = table_for(call)
    users = FakeUserTable({call["caller"]["user_id"]: user_for(call)})
    PROXY.prisma_client = FakePrisma(table, users) if call["database"] else None
    cache = BrokenCache() if call["refresh_fails"] else UserApiKeyCache()
    PROXY.user_api_key_cache = cache
    return asyncio.run(invoke(call, table))


def run(input_value: Input) -> list[JsonValue]:
    answers: list[JsonValue] = []
    for call in input_value["calls"]:
        answer = answer_for(call)
        answers.append(JSON.validate_python(answer))
    return answers
