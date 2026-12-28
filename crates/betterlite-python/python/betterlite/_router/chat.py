from betterlite._completion.arguments import CallValue, timeout_value
from betterlite._completion.completion import MODEL
from betterlite._completion.stream import CompletionOutcome
from betterlite._router.calls import Messages, RouterCalls

__all__ = ["RouterChat"]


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
        request_timeout = params.get("request_timeout")
        if request_timeout is not None:
            params["request_timeout"] = timeout_value(request_timeout)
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
