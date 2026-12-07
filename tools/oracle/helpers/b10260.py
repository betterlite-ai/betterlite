import io
from contextlib import redirect_stdout
from typing import Final, NotRequired, TypedDict

import litellm
from litellm.exceptions import ModelNotMappedError
from litellm.router import Router
from pydantic import JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Input(TypedDict):
    model: str
    custom_llm_provider: NotRequired[str]
    model_list: NotRequired[list[dict[str, JsonValue]]]


# litellm types the record as ModelInfo, which carries Any, and the helper reads no field, so no field is named.
class ModelInfoRecord(TypedDict):
    pass


def run(input_value: Input) -> JsonValue:
    litellm.suppress_debug_info = True
    model_list = input_value.get("model_list")
    if model_list is not None:
        with redirect_stdout(io.StringIO()):
            Router(model_list=model_list, ignore_invalid_deployments=True)
    try:
        record: ModelInfoRecord = litellm.get_model_info(
            input_value["model"], input_value.get("custom_llm_provider")
        )
    except ModelNotMappedError:
        return None
    return JSON.validate_python(record)
