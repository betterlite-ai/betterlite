from typing import TypeVar, overload

from fastapi import FastAPI
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.vector_store_endpoints import management_endpoints
from litellm.proxy.vector_store_files_endpoints import endpoints
from typing_extensions import override

from .wire import AuthAnswer, AuthCheck

_Default = TypeVar("_Default")


# the key check every route declares, answered without knowing which callback was asked for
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


# the vector store routes with the call's caller standing in for the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(endpoints.router)
        self.include_router(management_endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller
