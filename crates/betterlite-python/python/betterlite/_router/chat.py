from typing import Final

from pydantic import InstanceOf, JsonValue, TypeAdapter

from betterlite._completion.arguments import CallValue
from betterlite._completion.classes import Chat, Router

# Chat declares JSON parameters, but its router branch forwards Python values to request encoding.
_PARAMS: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(InstanceOf[dict[str, JsonValue]])


def router_chat(defaults: dict[str, CallValue], router: Router) -> Chat:
    chat = Chat(_PARAMS.validate_python(defaults), router_obj=router)
    if "model" in defaults:
        # Chat supplies model explicitly. The router resolves the default when it receives None.
        chat.completions.params = chat.params.copy()
        del chat.completions.params["model"]
    return chat
