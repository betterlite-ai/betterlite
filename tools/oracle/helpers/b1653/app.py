from typing import Final, TypeVar, overload

from fastapi import FastAPI
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints import coordination_redis_endpoints as endpoints
from typing_extensions import override

from .wire import AuthAnswer, AuthCheck, Call

USER_ID: Final = "oracle"
API_KEY: Final = "sk-hashed-value"
_Default = TypeVar("_Default")


class Overrides(dict[AuthCheck, AuthAnswer]):
    def __init__(self, answer: AuthAnswer) -> None:
        super().__init__()
        self.answer = answer

    def __bool__(self) -> bool:
        return True

    @overload
    def get(self, key: AuthCheck, default: None = None, /) -> AuthAnswer | None: ...

    @overload
    def get(self, key: AuthCheck, default: AuthAnswer, /) -> AuthAnswer: ...

    @overload
    def get(self, key: AuthCheck, default: _Default, /) -> AuthAnswer | _Default: ...

    @override
    def get(self, key: AuthCheck, default: _Default | None = None, /) -> AuthAnswer | _Default:
        del key, default
        return self.answer


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller


def caller_for(call: Call) -> UserAPIKeyAuth:
    if call.get("role") == "proxy_admin_viewer":
        role = LitellmUserRoles.PROXY_ADMIN_VIEW_ONLY
    else:
        role = LitellmUserRoles.PROXY_ADMIN
    return UserAPIKeyAuth(user_id=USER_ID, api_key=API_KEY, user_role=role)
