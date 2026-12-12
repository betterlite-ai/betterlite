import asyncio
from typing import Final, Protocol, TypedDict

from litellm.integrations.custom_guardrail import CustomGuardrail
from litellm.llms.base_llm.ocr.transformation import OCRResponse
from litellm.llms.mistral.ocr.guardrail_translation import OCRHandler
from pydantic import JsonValue, TypeAdapter

Fields = dict[str, JsonValue]
GUARD: Final = TypeAdapter(type[CustomGuardrail])
BASE: Final = type(CustomGuardrail(guardrail_name=None))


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


class Script(Protocol):
    replacements: list[JsonValue]


async def replace(
    self: Script, inputs: Fields, request_data: Fields, input_type: str, **_extra: JsonValue
) -> Fields:
    observed = {key: value for key, value in inputs.items() if key in {"texts", "model"}}
    request_data["seen"] = [input_type, observed]
    return {"texts": self.replacements}


async def translate(call: Input, handler: Handler, guard: CustomGuardrail) -> JsonValue:
    data = call["data"]
    if call["response"] is None:
        await handler.process_input_messages(data, guard)
        answer: list[JsonValue] = [data, None]
        return answer
    response = TypeAdapter(OCRResponse).validate_python(call["response"])
    result = await handler.process_output_response(
        response, guard, request_data=data, user_api_key_dict=call["user"]
    )
    checked = TypeAdapter(JsonValue).validate_json(result.model_dump_json(exclude_unset=True))
    answer = [data, checked]
    return answer


def run(input_value: Input) -> JsonValue:
    members = {
        "apply_guardrail": replace,
        "replacements": input_value["texts"],
        "records_own_guardrail_information": True,
    }
    guard = GUARD.validate_python(type("Fixture", (BASE,), members))(guardrail_name="ocr")
    return asyncio.run(translate(input_value, OCRHandler(), guard))
