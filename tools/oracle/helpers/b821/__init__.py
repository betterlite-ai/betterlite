from typing import Final

import litellm
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter

from .app import App
from .store import PROXY, FakePrisma
from .wire import Answer, Call, Caller, Input

LIST_PATH: Final = "/v1/access_group"
UNIFIED_LIST_PATH: Final = "/v1/unified_access_group"
GET_PATH: Final = "/v1/access_group"
UNIFIED_GET_PATH: Final = "/v1/unified_access_group"
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


def caller_of(caller: Caller) -> UserAPIKeyAuth:
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=LitellmUserRoles(caller["user_role"]),
    )


def path_for(call: Call) -> str:
    alias = call.get("alias")
    if call["route"] == "list":
        return UNIFIED_LIST_PATH if alias else LIST_PATH
    access_group_id = call.get("access_group_id")
    if access_group_id is None:
        raise ValueError("a get call names an access group id")
    prefix = UNIFIED_GET_PATH if alias else GET_PATH
    return f"{prefix}/{access_group_id}"


def ask(caller: UserAPIKeyAuth, url: str) -> Answer:
    client = TestClient(App(caller), raise_server_exceptions=False)
    response = client.get(url)
    return {"status": response.status_code, "body": BODY.validate_json(response.content)}


def answer_for(call: Call) -> Answer:
    caller = caller_of(call["caller"])
    database = call.get("database")
    PROXY.prisma_client = None if database is None else FakePrisma(database)
    return ask(caller, path_for(call))


def run(input_value: Input) -> list[Answer]:
    litellm.suppress_debug_info = True
    return [answer_for(call) for call in input_value["calls"]]
