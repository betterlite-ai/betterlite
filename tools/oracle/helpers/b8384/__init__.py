import json
from contextlib import redirect_stdout
from io import StringIO
from typing import Final, Literal, Protocol, TypeAlias, TypedDict

import litellm
from litellm.proxy.proxy_server import ProxyConfig
from litellm.types.router import SearchToolTypedDict
from pydantic import JsonValue, TypeAdapter

litellm.suppress_debug_info = True

JSON: Final = TypeAdapter(JsonValue)


class ParseCall(TypedDict):
    operation: Literal["parse"]
    config: dict[str, JsonValue]
    env: dict[str, str]


class MergeCall(TypedDict):
    operation: Literal["merge"]
    config: dict[str, JsonValue]
    db_search_tools: list[dict[str, object]]
    env: dict[str, str]


Input: TypeAlias = ParseCall | MergeCall


# parse_search_tools takes a bare dict, so the helper names the shape it takes
class SearchToolParser(Protocol):
    def parse_search_tools(
        self, config: dict[str, JsonValue]
    ) -> list[SearchToolTypedDict] | None: ...


class Harness(ProxyConfig):
    def merge(self, call: MergeCall) -> list[dict[str, object]]:
        config_tools = parse_tools(self, call["config"]) or []
        return self._merge_config_and_db_search_tools(
            config_tools, [dict(tool) for tool in call["db_search_tools"]]
        )


# parse_search_tools prints its banner and one line per tool, which no case compares
def parse_tools(
    parser: SearchToolParser, config: dict[str, JsonValue]
) -> list[SearchToolTypedDict] | None:
    with redirect_stdout(StringIO()):
        return parser.parse_search_tools(config)


def run(input_value: Input) -> JsonValue:
    harness = Harness()
    match input_value["operation"]:
        case "parse":
            parsed = parse_tools(harness, input_value["config"])
            if parsed is None:
                return {"search_tools": None}
            return {"search_tools": JSON.validate_json(json.dumps(parsed))}
        case "merge":
            merged = harness.merge(input_value)
            return {"search_tools": JSON.validate_json(json.dumps(merged))}
