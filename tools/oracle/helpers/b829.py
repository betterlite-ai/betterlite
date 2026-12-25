import contextlib
import io
import sys
from types import ModuleType
from typing import Final, Literal, NotRequired, TypedDict

from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.management_endpoints.budget_management_endpoints import router
from pydantic import JsonValue, TypeAdapter

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
AUTH: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)


class Input(TypedDict):
    route: Literal["settings", "list", "delete"]
    caller_role: str
    budget_id: str
    row: NotRequired[dict[str, JsonValue]]


class StoreRow(dict[str, JsonValue]):
    def model_dump(self, *, exclude_none: bool = False) -> dict[str, JsonValue]:
        return {
            key: value for key, value in self.items() if value is not None or not exclude_none
        }


# the budget table: the settings handler reads one row through find_first
class BudgetTable:
    def __init__(self, row: StoreRow | None) -> None:
        self.row = row

    async def find_first(self, *, where: dict[str, JsonValue]) -> StoreRow | None:
        if self.row is None or self.row.get("budget_id") != where["budget_id"]:
            return None
        return self.row


class FakeDb:
    def __init__(self, table: BudgetTable) -> None:
        self.litellm_budgettable = table


class FakePrisma:
    def __init__(self, table: BudgetTable) -> None:
        self.db = FakeDb(table)


class ProxyServer(ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None


class CallerAnswer:
    def __init__(self, caller: UserAPIKeyAuth) -> None:
        self.caller = caller

    def __call__(self) -> UserAPIKeyAuth:
        return self.caller


# the management routes with the call's caller in place of the key check
def app_for(caller: UserAPIKeyAuth) -> FastAPI:
    app = FastAPI()
    app.dependency_overrides[user_api_key_auth] = CallerAnswer(caller)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3433
    app.include_router(router)
    return app


def ask(input_value: Input, caller: UserAPIKeyAuth) -> JsonValue:
    client = TestClient(app_for(caller), raise_server_exceptions=False)
    if input_value["route"] == "settings":
        response = client.request(
            "GET", "/budget/settings", params={"budget_id": input_value["budget_id"]}
        )
    elif input_value["route"] == "delete":
        payload: dict[str, JsonValue] = {"id": input_value["budget_id"]}
        response = client.post("/budget/delete", json=payload)
    else:
        response = client.get("/budget/list")
    body = JSON.validate_json(response.content)
    answer_body: dict[str, JsonValue] = {"status": response.status_code, "body": body}
    return JSON.validate_python(answer_body)


def answer(input_value: Input) -> JsonValue:
    proxy = ProxyServer(PROXY_MODULE)
    row = input_value.get("row")
    table = BudgetTable(None if row is None else StoreRow(row))
    proxy.prisma_client = FakePrisma(table)
    sys.modules[PROXY_MODULE] = proxy
    fields: dict[str, JsonValue] = {"user_role": input_value["caller_role"]}
    caller = AUTH.validate_python(fields)
    return ask(input_value, caller)


def run(input_value: Input) -> JsonValue:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with contextlib.redirect_stdout(io.StringIO()):
        value = answer(input_value)
    return JSON.validate_python(value)
