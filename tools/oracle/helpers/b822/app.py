from typing import TypeVar, overload

from fastapi import FastAPI
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.management_endpoints.access_group_endpoints import router
from typing_extensions import override

from .wire import AuthAnswer, AuthCheck

_Default = TypeVar("_Default")


# the key check lookup, answered without knowing which callback was asked for
class AuthOverrides(dict[AuthCheck, AuthAnswer]):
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


# the write routes with the call's caller in place of the key check
class WriteApp(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = AuthOverrides(self.answer)
        self.include_router(router)

    def answer(self) -> UserAPIKeyAuth:
        return self.caller


def app_for(caller: UserAPIKeyAuth) -> FastAPI:
    return WriteApp(caller)
