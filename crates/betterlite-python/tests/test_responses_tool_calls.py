import importlib
from typing import Final, Protocol

from pydantic import BaseModel, JsonValue, TypeAdapter
from responses_server import CHAT_PATH, GOOD_KEY, GOOD_MODEL, TOOL_NAME, ResponsesServer
from typing_extensions import TypedDict

from betterlite.integrations.custom_guardrail import CustomGuardrail
from betterlite.responses.main import responses

FIRST_INPUT: Final = "look it up"
OUTPUT: Final = "done"
GUARDRAIL_NAME: Final = "probe"
CALL_TYPE: Final = "responses"
FUNCTION_TOOL: Final[dict[str, JsonValue]] = {
    "type": "function",
    "name": TOOL_NAME,
    "parameters": {"type": "object", "properties": {}},
}


class SentCall(TypedDict, total=False):
    id: str


class SentMessage(TypedDict, total=False):
    role: str
    tool_calls: list[SentCall]
    tool_call_id: str


MESSAGES: Final[TypeAdapter[list[SentMessage]]] = TypeAdapter(list[SentMessage])


class ReferenceCall(Protocol):
    def __call__(self, **kwargs: JsonValue) -> BaseModel: ...


class ReferencePackage(Protocol):
    def __getattr__(self, name: str) -> ReferenceCall: ...


class MessagesCall(Protocol):
    def __call__(self, call_type: str, data: dict[str, JsonValue]) -> list[JsonValue] | None: ...


class ReferenceGuardrail(Protocol):
    def __getattr__(self, name: str) -> MessagesCall: ...


class GuardrailClass(Protocol):
    def __call__(self, *, guardrail_name: str) -> ReferenceGuardrail: ...


class GuardrailModule(Protocol):
    def __getattr__(self, name: str) -> GuardrailClass: ...


LITELLM: ReferencePackage = importlib.import_module("litellm")
LITELLM_GUARDRAILS: GuardrailModule = importlib.import_module(
    "litellm.integrations.custom_guardrail"
)


# both packages answer one chat-path call each, so each process cache holds the server's tool call
def first_step(server: ResponsesServer, call_id: str) -> None:
    server.tool_call_id = call_id
    responses(
        input=FIRST_INPUT, model=GOOD_MODEL, tools=[FUNCTION_TOOL], api_base=server.url,
        api_key=GOOD_KEY, use_chat_completions_api=True,
    )
    LITELLM.responses(
        input=FIRST_INPUT, model=GOOD_MODEL, tools=[FUNCTION_TOOL], api_base=server.url,
        api_key=GOOD_KEY, use_chat_completions_api=True,
    )


def test_tool_calls_replay() -> None:
    call_id = "call_replay"
    step_two: list[JsonValue] = [
        {"type": "function_call_output", "call_id": call_id, "output": OUTPUT},
    ]
    with ResponsesServer() as server:
        first_step(server, call_id)
        responses(
            input=step_two, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
            use_chat_completions_api=True,
        )
        ours = server.calls[-1]
        LITELLM.responses(
            input=step_two, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
            use_chat_completions_api=True,
        )
        reference = server.calls[-1]
    assert ours["path"] == CHAT_PATH
    assert reference["path"] == CHAT_PATH
    sent = MESSAGES.validate_python(ours["body"]["messages"])
    assert [message.get("role") for message in sent] == ["assistant", "tool"]
    assert sent[0].get("tool_calls") == [{"id": call_id}]
    assert sent[1].get("tool_call_id") == call_id
    assert ours["body"]["messages"] == reference["body"]["messages"]


def test_tool_calls_guardrail() -> None:
    call_id = "call_guardrail"
    with ResponsesServer() as server:
        first_step(server, call_id)
    output: dict[str, JsonValue] = {
        "type": "function_call_output", "call_id": call_id, "output": OUTPUT,
    }
    data: dict[str, JsonValue] = {"input": [output]}
    ours = CustomGuardrail(guardrail_name=GUARDRAIL_NAME).get_guardrails_messages_for_call_type(
        CALL_TYPE, data
    )
    reference = LITELLM_GUARDRAILS.CustomGuardrail(
        guardrail_name=GUARDRAIL_NAME
    ).get_guardrails_messages_for_call_type(CALL_TYPE, data)
    sent = MESSAGES.validate_python(ours)
    assert [message.get("role") for message in sent] == ["assistant", "tool"]
    assert sent[0].get("tool_calls") == [{"id": call_id}]
    assert ours == reference
