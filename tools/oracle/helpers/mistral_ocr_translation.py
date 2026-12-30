import asyncio
from typing import Final, Literal, Protocol, overload

from litellm.integrations.custom_guardrail import CustomGuardrail
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.base_llm.ocr.transformation import OCRResponse
from litellm.llms.mistral.ocr.guardrail_translation import OCRHandler
from litellm.types.utils import GenericGuardrailAPIInputs
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

Fields = dict[str, JsonValue]
JSON: Final = TypeAdapter(JsonValue)
FIELDS: Final = TypeAdapter(Fields)
# the keys GenericGuardrailAPIInputs declares; the user_api_key_* keys merged in are outside it
DECLARED: Final = frozenset(
    {
        "texts",
        "images",
        "tools",
        "tool_calls",
        "structured_messages",
        "model",
        "stream_holdback_chars",
    }
)


class Input(TypedDict):
    data: Fields
    user: Fields | None
    response: Fields | None
    texts: list[str]


class OCRFields(TypedDict, total=False):
    texts: list[str]


class Handler(Protocol):
    async def process_input_messages(
        self, data: Fields, guardrail_to_apply: CustomGuardrail
    ) -> None: ...

    async def process_output_response(
        self,
        response: OCRResponse,
        guardrail_to_apply: CustomGuardrail,
        *,
        request_data: Fields,
        user_api_key_dict: Fields | None,
    ) -> OCRResponse: ...


class FixtureMeta(type): ...


class Fixture(CustomGuardrail, metaclass=FixtureMeta):
    replacements: list[str]

    def __init__(self, replacements: list[str]) -> None:
        self.replacements = replacements

    # Keep LiteLLM's full guardrail contract while recording every declared input the handler set.
    @overload
    async def apply_guardrail(
        self,
        inputs: GenericGuardrailAPIInputs,
        request_data: Fields,
        input_type: Literal["request"],
        logging_obj: Logging | None = None,
    ) -> GenericGuardrailAPIInputs: ...

    @overload
    async def apply_guardrail(
        self,
        inputs: GenericGuardrailAPIInputs,
        request_data: Fields,
        input_type: Literal["request", "response"],
        logging_obj: Logging | None = None,
    ) -> GenericGuardrailAPIInputs: ...

    @override
    async def apply_guardrail(
        self,
        inputs: GenericGuardrailAPIInputs,
        request_data: Fields,
        input_type: Literal["request", "response"],
        logging_obj: Logging | None = None,
    ) -> OCRFields:
        del logging_obj
        # the declared structured_messages, tools and tool_calls types carry Any
        pairs = inputs.items()  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/utils.py#L4536-L4547
        declared = {key: value for key, value in pairs if key in DECLARED}
        observed = FIELDS.validate_python(declared)
        seen: list[JsonValue] = [input_type, observed]
        request_data["seen"] = JSON.validate_python(seen)
        reply: GenericGuardrailAPIInputs = {"texts": self.replacements}
        result: OCRFields = reply
        return result


Fixture.records_own_guardrail_information = True


async def translate(call: Input, handler: Handler, guard: CustomGuardrail) -> list[JsonValue]:
    data = call["data"]
    if call["response"] is None:
        await handler.process_input_messages(data, guard)
        return [data, None]
    response = TypeAdapter(OCRResponse).validate_python(call["response"])
    result = await handler.process_output_response(
        response, guard, request_data=data, user_api_key_dict=call["user"]
    )
    checked = TypeAdapter(JsonValue).validate_json(result.model_dump_json(exclude_unset=True))
    return [data, checked]


def run(input_value: Input) -> JsonValue:
    handler = OCRHandler()
    guard = Fixture(input_value["texts"])
    return asyncio.run(translate(input_value, handler, guard))
