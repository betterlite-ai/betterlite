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


class Input(TypedDict):
    data: Fields
    user: Fields | None
    response: Fields | None
    texts: list[str]


class OCRFields(TypedDict, total=False):
    texts: list[str]
    model: str | None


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

    # Both handler paths use LiteLLM's full input type. Only the OCR fields
    # are read or replaced, and unrelated chat fields can contain Any.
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
        input_type: Literal["response"],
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
        fields: OCRFields = inputs
        observed: dict[str, JsonValue] = {}
        texts = fields.get("texts")
        if texts is not None:
            observed["texts"] = JSON.validate_python(texts)
        model = fields.get("model")
        if model is not None:
            observed["model"] = model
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
