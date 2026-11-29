import asyncio
import json
from typing import Final, Literal, TypedDict, TypeAlias

import litellm
from litellm.router_utils.search_api_router import SearchAPIRouter
from litellm.types.router import SearchToolTypedDict
from pydantic import JsonValue, TypeAdapter

litellm.suppress_debug_info = True

JSON: Final = TypeAdapter(JsonValue)


# one database row as update_router_search_tools receives it, extra fields and all
class Row(TypedDict, total=False):
    search_tool_id: str | None
    search_tool_name: str | None
    litellm_params: dict[str, JsonValue]
    search_tool_info: JsonValue


class MatchingInput(TypedDict):
    operation: Literal["matching"]
    search_tools: list[Row]
    search_tool_name: str


class ReplaceInput(TypedDict):
    operation: Literal["replace"]
    search_tools: list[Row]


class SelectInput(TypedDict):
    operation: Literal["select"]
    search_tools: list[Row]
    search_tool_name: str
    call_params: dict[str, JsonValue]


Input: TypeAlias = MatchingInput | ReplaceInput | SelectInput


class Router:
    def __init__(self) -> None:
        self.search_tools: list[SearchToolTypedDict] = []


# the call async_search_with_fallbacks_helper makes into the original search function
class Recorded(TypedDict):
    search_provider: str
    api_key: str | None
    api_base: str | None
    params: dict[str, JsonValue]


class Recorder:
    def __init__(self) -> None:
        self.call: Recorded | None = None

    async def __call__(
        self,
        *,
        search_provider: str,
        api_key: str | None,
        api_base: str | None,
        **params: JsonValue,
    ) -> None:
        self.call = Recorded(
            search_provider=search_provider,
            api_key=api_key,
            api_base=api_base,
            params=dict(params),
        )


async def install_tools(router: Router, rows: list[Row]) -> None:
    await SearchAPIRouter.update_router_search_tools(
        router_instance=router, search_tools=rows
    )


def loaded(rows: list[Row]) -> Router:
    router = Router()
    asyncio.run(install_tools(router, rows))
    return router


async def replay(
    router: Router,
    search_tool_name: str,
    recorder: Recorder,
    call_params: dict[str, JsonValue],
) -> None:
    await SearchAPIRouter.async_search_with_fallbacks_helper(
        router_instance=router,
        model=search_tool_name,
        original_generic_function=recorder,
        **call_params,
    )


def matching(call: MatchingInput) -> JsonValue:
    router = loaded(call["search_tools"])
    # get_matching_search_tools declares a bare list, so the JSON round trip lands it in our own types
    return {
        "matching": JSON.validate_json(
            json.dumps(
                SearchAPIRouter.get_matching_search_tools(
                    router_instance=router,
                    search_tool_name=call["search_tool_name"],
                )
            )
        )
    }


def replace(call: ReplaceInput) -> JsonValue:
    router = loaded(call["search_tools"])
    return {"search_tools": JSON.validate_json(json.dumps(router.search_tools))}


def select(call: SelectInput) -> JsonValue:
    router = loaded(call["search_tools"])
    recorder = Recorder()
    asyncio.run(
        replay(router, call["search_tool_name"], recorder, call["call_params"])
    )
    recorded = recorder.call
    if recorded is None:
        raise ValueError("the search function was not called")
    return {
        "search_provider": recorded["search_provider"],
        "api_key": recorded["api_key"],
        "api_base": recorded["api_base"],
        "params": recorded["params"],
    }


def run(input_value: Input) -> JsonValue:
    if input_value["operation"] == "matching":
        return matching(input_value)
    if input_value["operation"] == "replace":
        return replace(input_value)
    return select(input_value)
