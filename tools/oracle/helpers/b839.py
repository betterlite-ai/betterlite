import asyncio
import copy
import sys
import types
from collections.abc import Generator
from contextlib import contextmanager
from typing import Final, Literal, NotRequired, Protocol, TypedDict

from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints.model_management_endpoints import (
    UpdatePublicModelGroupsRequest,
    update_public_model_groups,
    update_useful_links,
)
from litellm.types.proxy.management_endpoints.model_management_endpoints import (
    UpdateUsefulLinksRequest,
)
from pydantic import BaseModel, JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Caller(TypedDict):
    user_role: str | None
    user_id: str | None


class PublicGroupsCall(TypedDict):
    route: Literal["public_groups"]
    caller: Caller
    store_model_in_db: bool
    stored: NotRequired[JsonValue]
    model_groups: list[str]


class UsefulLinksCall(TypedDict):
    route: Literal["useful_links"]
    caller: Caller
    store_model_in_db: bool
    stored: NotRequired[JsonValue]
    useful_links: dict[str, JsonValue]


class Input(TypedDict):
    calls: list[PublicGroupsCall | UsefulLinksCall]


class Answer(TypedDict):
    status: int
    body: JsonValue
    stored: JsonValue


# the status and body a Starlette HTTPException renders through LiteLLM's handler
class Rejection(BaseModel):
    status_code: int
    detail: JsonValue


# the two methods the endpoints call on litellm.proxy.proxy_server.proxy_config
class ConfigStore(Protocol):
    async def get_config(self) -> dict[str, JsonValue]: ...

    async def save_config(self, new_config: dict[str, JsonValue]) -> None: ...


class FakeProxyConfig(ConfigStore):
    def __init__(self) -> None:
        self.stored: JsonValue = None

    @override
    async def get_config(self) -> dict[str, JsonValue]:
        if self.stored is None:
            return {}
        return {"litellm_settings": copy.deepcopy(self.stored)}

    @override
    async def save_config(self, new_config: dict[str, JsonValue]) -> None:
        self.stored = copy.deepcopy(new_config.get("litellm_settings"))


# the proxy module the endpoints import their config and flag from inside a request
class ProxyServer(types.ModuleType):
    proxy_config: FakeProxyConfig
    store_model_in_db: bool


@contextmanager
def fake_proxy(config: FakeProxyConfig, *, store_model_in_db: bool) -> Generator[None]:
    proxy_server = ProxyServer(PROXY_MODULE)
    proxy_server.proxy_config = config
    proxy_server.store_model_in_db = store_model_in_db
    saved = sys.modules.get(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = proxy_server
    try:
        yield
    finally:
        if saved is None:
            del sys.modules[PROXY_MODULE]
        else:
            sys.modules[PROXY_MODULE] = saved


def caller_of(caller: Caller) -> UserAPIKeyAuth:
    role = None if caller["user_role"] is None else LitellmUserRoles(caller["user_role"])
    return UserAPIKeyAuth(user_id=caller["user_id"], user_role=role)


def rejection(error: HTTPException) -> tuple[int, JsonValue]:
    rejected = Rejection.model_validate(error, from_attributes=True)
    return rejected.status_code, {"detail": rejected.detail}


async def invoke(
    call: PublicGroupsCall | UsefulLinksCall, caller: UserAPIKeyAuth
) -> tuple[int, JsonValue]:
    if call["route"] == "public_groups":
        groups = UpdatePublicModelGroupsRequest(model_groups=call["model_groups"])
        groups_body: JsonValue = BODY.validate_python(await update_public_model_groups(request=groups, user_api_key_dict=caller))  # type: ignore[misc]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L2789-L2792
        return 200, groups_body
    links = UpdateUsefulLinksRequest.model_validate({"useful_links": call["useful_links"]})  # type: ignore[misc]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/proxy/management_endpoints/model_management_endpoints.py#L16-L20
    links_body: JsonValue = BODY.validate_python(await update_useful_links(request=links, user_api_key_dict=caller))  # type: ignore[misc]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L2876-L2879
    return 200, links_body


async def answer_all(
    calls: list[PublicGroupsCall | UsefulLinksCall], config: FakeProxyConfig
) -> list[Answer]:
    answers: list[Answer] = []
    for call in calls:
        stored = call.get("stored")
        if stored is not None:
            config.stored = stored
        caller = caller_of(call["caller"])
        with fake_proxy(config, store_model_in_db=call["store_model_in_db"]):
            try:
                status, body = await invoke(call, caller)
            except HTTPException as error:
                status, body = rejection(error)
        answers.append({"status": status, "body": body, "stored": config.stored})
    return answers


def run(input_value: Input) -> list[Answer]:
    config = FakeProxyConfig()
    return asyncio.run(answer_all(input_value["calls"], config))
