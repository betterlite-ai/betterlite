from collections.abc import Mapping
from copy import deepcopy

from typing_extensions import override

from betterlite._completion.arguments import JSON_OBJECT, CallValue, timeout_value
from betterlite._completion.completion import MODEL
from betterlite._completion.stream import CompletionOutcome
from betterlite._native import NativeRouter
from betterlite._router import calls
from betterlite._router.calls import Messages, RouterStream
from betterlite._router.endpoint_table import logit_bias_value
from betterlite.types.utils import ModelResponse

__all__ = ["RouterCalls", "RouterChat"]


class RouterCalls(calls.RouterCalls):
    def __init__(
        self, native_router: NativeRouter, defaults: Mapping[str, CallValue] | None = None,
    ) -> None:
        super().__init__(native_router)
        self.default_litellm_params: dict[str, CallValue] = (
            {} if defaults is None else deepcopy(dict(defaults))
        )
        self.chat = RouterChat(self, self.default_litellm_params)

    def _apply_defaults(self, kwargs: dict[str, CallValue]) -> None:
        for key, value in self.default_litellm_params.items():
            if value is None or key in ("model", "messages"):
                continue
            if key == "metadata" and (metadata := kwargs.get(key)) is not None:
                # LiteLLM overlays metadata defaults but gives ordinary call arguments priority.
                kwargs[key] = {
                    **JSON_OBJECT.validate_python(metadata), **JSON_OBJECT.validate_python(value),
                }
            else:
                kwargs.setdefault(key, value)
        if (bias := kwargs.get("logit_bias")) is not None:
            kwargs["logit_bias"] = logit_bias_value(bias)
        if (request_timeout := kwargs.get("request_timeout")) is not None:
            kwargs["request_timeout"] = timeout_value(request_timeout)

    @override
    def completion(
        self, model: str, messages: Messages, **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        self._apply_defaults(kwargs)
        return super().completion(model, messages, **kwargs)

    @override
    async def acompletion(
        self, model: str, messages: Messages,
        stream: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L2783
        **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        self._apply_defaults(kwargs)
        kwargs.pop("stream", None)
        return await super().acompletion(model, messages, stream=stream, **kwargs)


class _ChatCalls:
    def __init__(self, router: RouterCalls, params: dict[str, CallValue]) -> None:
        self.router_obj = router
        self.params = params

    def _arguments(
        self, model: str | None, overrides: dict[str, CallValue],
    ) -> tuple[str, dict[str, CallValue]]:
        self.params.update(overrides)
        params = self.params.copy()
        configured = params.pop("model", None)
        selected = model or MODEL.validate_python(configured)
        if selected is None:
            raise ValueError("A model is required for router chat")
        return selected, params


class _Completions(_ChatCalls):
    def create(
        self, messages: Messages, model: str | None = None, **kwargs: CallValue,
    ) -> CompletionOutcome:
        selected, params = self._arguments(model, kwargs)
        return self.router_obj.completion(selected, messages, **params)


class _AsyncCompletions(_ChatCalls):
    async def create(
        self, messages: Messages, model: str | None = None, **kwargs: CallValue,
    ) -> CompletionOutcome:
        selected, params = self._arguments(model, kwargs)
        stream = params.pop("stream", False)
        if stream is not True and stream is not False:
            raise ValueError("stream must be a boolean")
        return await self.router_obj.acompletion(selected, messages, stream=stream, **params)


class RouterChat:
    def __init__(self, router: RouterCalls, params: dict[str, CallValue]) -> None:
        # Chat and completions share Python values. Only the native request needs JSON.
        self.params = params
        self.completions: _Completions | _AsyncCompletions
        if params.get("acompletion") is True:
            del params["acompletion"]
            self.completions = _AsyncCompletions(router, params)
        else:
            self.completions = _Completions(router, params)
