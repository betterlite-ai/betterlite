from typing import Final, Protocol, TypeVar, cast, overload

from fastapi import FastAPI
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.fine_tuning_endpoints import endpoints
from pydantic import JsonValue
from typing_extensions import override

from .wire import AuthAnswer, AuthCheck

_Default = TypeVar("_Default")


# set_fine_tuning_config is untyped in LiteLLM, so the module's setter enters our types here
class EndpointsConfig(Protocol):
    def set_fine_tuning_config(self, config: JsonValue) -> None: ...


FINE_TUNING: Final = cast(EndpointsConfig, endpoints)  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/fine_tuning_endpoints/endpoints.py#L32-L46


# the module global the endpoint's lookup reads: cleared first so a previous call's list never leaks
def apply_config(config: list[JsonValue] | None) -> None:
    endpoints.fine_tuning_config = None
    if config is not None:
        FINE_TUNING.set_fine_tuning_config(config)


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


# the two cancel aliases with the call's caller standing in for the key check
class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, caller: UserAPIKeyAuth) -> None:
        super().__init__()
        self.caller = caller
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return self.caller
