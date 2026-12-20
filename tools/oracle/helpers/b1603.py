from typing import TypedDict

from litellm.types.tag_management import TagUpdateRequest
from pydantic import JsonValue, TypeAdapter


class Input(TypedDict):
    body: dict[str, JsonValue]


class Report(TypedDict):
    fields_set: list[str]
    dump: dict[str, JsonValue]


OBJECT: TypeAdapter[dict[str, JsonValue]] = TypeAdapter(dict[str, JsonValue])


def run(input_value: Input) -> Report:
    request = TagUpdateRequest.model_validate(input_value["body"])  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/tag_management.py#L37
    return {
        "fields_set": sorted(request.model_fields_set),
        "dump": OBJECT.validate_json(request.model_dump_json(exclude_none=True)),
    }
