import asyncio
from typing import Protocol, TypedDict, cast

from litellm.integrations.custom_guardrail import CustomGuardrail
from litellm.llms.base_llm.ocr.transformation import OCRResponse
from litellm.llms.mistral.ocr.guardrail_translation import OCRHandler
from pydantic import JsonValue, TypeAdapter

Fields = dict[str, JsonValue]


class Input(TypedDict):
    data: Fields
    user: Fields | None
    response: Fields | None
    texts: list[JsonValue]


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


class Fixture:
    def __init__(self, replacements: list[JsonValue]) -> None:
        self.replacements = replacements
        self.records_own_guardrail_information = True

    async def apply_guardrail(
        self,
        inputs: Fields,
        request_data: Fields,
        input_type: str,
        **_extra: JsonValue,
    ) -> Fields:
        observed = {key: value for key, value in inputs.items() if key in {"texts", "model"}}
        request_data["seen"] = [input_type, observed]
        return {"texts": self.replacements}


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
    guard = cast(CustomGuardrail, Fixture(input_value["texts"]))  # pyright: ignore[reportInvalidCast]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/custom_guardrail.py#L172
    return asyncio.run(translate(input_value, OCRHandler(), guard))
