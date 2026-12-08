import asyncio
from collections.abc import Awaitable, Callable
from typing import Final, TypeAlias, cast

import litellm
from fastapi import FastAPI, Request
from fastapi.testclient import TestClient
from litellm.models.organization_membership import LiteLLM_OrganizationMembershipTable
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy import proxy_server
from litellm.proxy._types import LitellmUserRoles, ProxyException, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import organization_endpoints
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue
from starlette.types import ExceptionHandler

from .fakes import FakeDb, FakePrisma
from .types import CREATED_AT, JSON, Answer, Input, MembershipSeed

litellm.suppress_debug_info = True

AuthCheck: TypeAlias = Callable[[Request], Awaitable[UserAPIKeyAuth]]
AuthAnswer: TypeAlias = Callable[[], UserAPIKeyAuth]


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = {
            cast(AuthCheck, user_api_key_auth): self.auth  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3432-L3441
        }
        self.include_router(organization_endpoints.router)
        self.add_exception_handler(
            ProxyException,
            cast(ExceptionHandler, proxy_server.openai_exception_handler),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L1892-L1919
        )

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def cache_user(input_value: Input, caller_id: str) -> LiteLLM_UserTable:
    rows = [MembershipSeed.model_validate(dict(row)) for row in input_value["seed"]["memberships"]]
    memberships = [
        LiteLLM_OrganizationMembershipTable(
            user_id=row.user_id,
            organization_id=row.organization_id,
            user_role=row.user_role,
            created_at=CREATED_AT,
            updated_at=CREATED_AT,
        )
        for row in rows
        if row.user_id == caller_id
    ]
    return LiteLLM_UserTable(user_id=caller_id, organization_memberships=memberships)


def call(client: TestClient, input_value: Input) -> Answer:
    body = JSON.dump_json(input_value["request"])
    headers = {"content-type": "application/json"}
    endpoint = input_value["endpoint"]
    if endpoint == "add":
        method, path = "POST", "/organization/member_add"
    elif endpoint == "update":
        method, path = "PATCH", "/organization/member_update"
    else:
        method, path = "DELETE", "/organization/member_delete"
    response = client.request(method, path, content=body, headers=headers)
    return Answer(status=response.status_code, body=JSON.validate_json(response.content), state=None)


def state_of(database: FakePrisma | None) -> JsonValue | None:
    if database is None:
        return None
    db: FakeDb = database.db
    return JSON.validate_python(
        {
            "users": [
                JSON.validate_json(user.model_dump_json()) for user in db.litellm_usertable.users
            ],
            "memberships": [
                JSON.validate_json(row.model_dump_json())
                for row in db.litellm_organizationmembership.rows
            ],
            "budgets": [
                JSON.validate_json(budget.model_dump_json())
                for budget in db.litellm_budgettable.budgets
            ],
        }
    )


async def answer_for(input_value: Input) -> JsonValue:
    database = FakePrisma(input_value) if input_value["database"] else None
    proxy_server.prisma_client = cast(PrismaClient | None, database)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2609
    proxy_server.premium_user = True
    caller = input_value["caller"]
    caller_id = caller["user_id"]
    if caller_id is not None:
        cache = UserApiKeyCache()
        await cache.async_set_cache(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/user_api_key_cache.py#L215-L233
            key=caller_id,
            value=cache_user(input_value, caller_id),
            model_type=LiteLLM_UserTable,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/user.py#L19
        )
        proxy_server.user_api_key_cache = cache
    role = None if caller["user_role"] is None else LitellmUserRoles(caller["user_role"])
    client = TestClient(
        App(UserAPIKeyAuth(user_id=caller_id, user_role=role)),
        raise_server_exceptions=False,
    )
    answer = call(client, input_value)
    answer["state"] = state_of(database)
    return JSON.validate_python(answer)


def run(input_value: Input) -> JsonValue:
    with asyncio.Runner() as runner:
        return runner.run(answer_for(input_value))
