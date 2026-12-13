import asyncio
from typing import Literal, Protocol, TypedDict

from litellm.integrations.custom_guardrail import CustomGuardrail
from litellm.litellm_core_utils.litellm_logging import Logging as LiteLLMLoggingObj
from litellm.llms.base_llm.ocr.transformation import OCRResponse
from litellm.llms.mistral.ocr.guardrail_translation import OCRHandler
from litellm.types.utils import GenericGuardrailAPIInputs
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

Fields = dict[str, JsonValue]


class Input(TypedDict):
    data: Fields
    user: Fields | None
    response: Fields | None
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


class Fixture(CustomGuardrail):
    records_own_guardrail_information = True

    def __init__(self, replacements: list[str]) -> None:
        super().__init__()
        self.replacements: list[str] = replacements

    @override
    async def apply_guardrail(
        self,
        inputs: GenericGuardrailAPIInputs,
        request_data: Fields,
        input_type: Literal["request", "response"],
        logging_obj: LiteLLMLoggingObj | None = None,
    ) -> GenericGuardrailAPIInputs:
        observed = {key: value for key, value in inputs.items() if key in {"texts", "model"}}
        request_data["seen"] = [input_type, observed]
        checked = await super().apply_guardrail(inputs, request_data, input_type, logging_obj)
        checked["texts"] = self.replacements
        return checked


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
    guard = Fixture(input_value["texts"])
    return asyncio.run(translate(input_value, OCRHandler(), guard))
