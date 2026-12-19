from typing import TypedDict

from litellm.proxy.common_utils.json_merge_patch import apply_json_merge_patch
from pydantic import JsonValue


class Input(TypedDict):
    depths: list[int]


def run(input_value: Input) -> JsonValue:
    results: list[JsonValue] = []
    for depth in input_value["depths"]:
        patch: JsonValue = 1
        for _ in range(depth):
            patch = {"a": patch}
        try:
            apply_json_merge_patch(None, patch)
        except ValueError as error:
            results.append({"depth": depth, "error": str(error)})
        else:
            results.append({"depth": depth, "error": None})
    return {"results": results}
