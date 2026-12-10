from typing import TypedDict

from litellm.proxy.common_utils.json_merge_patch import apply_json_merge_patch
from pydantic import JsonValue


class Input(TypedDict):
    depths: list[int]


def nested(depth: int) -> JsonValue:
    patch: JsonValue = 1
    for _ in range(depth):
        wrapped: dict[str, JsonValue] = {"a": patch}
        patch = wrapped
    return patch


def outcome(depth: int) -> JsonValue:
    try:
        apply_json_merge_patch(None, nested(depth))
    except ValueError as error:
        return {"depth": depth, "error": str(error)}
    return {"depth": depth, "error": None}


def run(input_value: Input) -> JsonValue:
    return {"results": [outcome(depth) for depth in input_value["depths"]]}
