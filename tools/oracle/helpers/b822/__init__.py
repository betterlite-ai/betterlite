from typing import Final

import litellm
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter

from .app import WriteApp
from .store import PROXY, FakeDb, FakePrisma, tables_of
from .wire import Answer, Call, Caller, Input

LIST_PATH: Final = "/v1/access_group"
UNIFIED_LIST_PATH: Final = "/v1/unified_access_group"
GROUP_PATH: Final = "/v1/access_group"
UNIFIED_GROUP_PATH: Final = "/v1/unified_access_group"
METHODS: Final[dict[str, str]] = {
    "create": "POST",
    "update": "PUT",
    "delete": "DELETE",
}
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


def caller_of(caller: Caller) -> UserAPIKeyAuth:
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=LitellmUserRoles(caller["user_role"]),
    )


def path_for(call: Call) -> str:
    alias = call.get("alias")
    if call["route"] == "create":
        return UNIFIED_LIST_PATH if alias else LIST_PATH
    access_group_id = call.get("access_group_id")
    if access_group_id is None:
        raise ValueError("a write call on one group names its id")
    prefix = UNIFIED_GROUP_PATH if alias else GROUP_PATH
    return f"{prefix}/{access_group_id}"


def ask(caller: UserAPIKeyAuth, call: Call, url: str, db: FakeDb) -> Answer:
    client = TestClient(WriteApp(caller), raise_server_exceptions=False)
    body = call.get("body")
    method = METHODS[call["route"]]
    response = (
        client.request(method, url)
        if body is None
        else client.request(method, url, json=body)
    )
    payload = None if response.content == b"" else BODY.validate_json(response.content)
    return {"status": response.status_code, "body": payload, "tables": tables_of(db)}


def answer_for(call: Call) -> Answer:
    caller = caller_of(call["caller"])
    database = call.get("database")
    db = FakeDb(database)
    PROXY.prisma_client = None if database is None else FakePrisma(db)
    return ask(caller, call, path_for(call), db)


def run(input_value: Input) -> list[Answer]:
    litellm.suppress_debug_info = True
    return [answer_for(call) for call in input_value["calls"]]
