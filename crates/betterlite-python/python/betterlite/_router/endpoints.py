import json
from typing import Final, TypeAlias

from pydantic import JsonValue, TypeAdapter

from betterlite._completion.arguments import CallValue
from betterlite._native import NativeError, NativeRouterChatStream, NativeRouterMessagesStream
from betterlite._router.calls import (
    ItemFailure,
    RouterReply,
    model_response,
    native_errors,
    router_error,
)
from betterlite._router.endpoint_table import (
    Answer,
    EndpointTable,
    answer_from,
    endpoint_request,
)
from betterlite.types.llms.openai.core.aliases import FileTypes
from betterlite.types.utils import ModelResponse

Item: TypeAlias = ItemFailure | RouterReply
Answers: TypeAlias = list[ModelResponse | Exception]
BATCHES: Final[TypeAdapter[list[Item] | list[list[Item]]]] = TypeAdapter(
    list[Item] | list[list[Item]]
)


def batch_result(items: list[Item]) -> Answers:
    answers: Answers = []
    for item in items:
        if "error" in item:
            answers.append(router_error(NativeError(json.dumps(item))))
        else:
            answers.append(model_response(item))
    return answers


class RouterEndpoints(EndpointTable):
    def _invoke(self, kind: str, kwargs: dict[str, CallValue]) -> Answer:
        with native_errors():
            raw = self.native_endpoints.call(kind, endpoint_request(kwargs))
            return answer_from(kind, raw)

    async def _ainvoke(self, kind: str, kwargs: dict[str, CallValue]) -> Answer:
        with native_errors():
            raw = await self.native_endpoints.acall(kind, endpoint_request(kwargs))
            return answer_from(kind, raw)

    def embedding(
        self, model: str,
        input: JsonValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5866
        is_async: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5867
        **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(model=model, input=input)
        return self._invoke("embedding", kwargs)

    async def aembedding(
        self, model: str,
        input: JsonValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5933
        is_async: bool | None = True,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5934
        **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(model=model, input=input)
        return await self._ainvoke("aembedding", kwargs)

    def image_generation(self, prompt: str, model: str, **kwargs: CallValue) -> Answer:
        kwargs.update(prompt=prompt, model=model)
        return self._invoke("image_generation", kwargs)

    async def aimage_generation(self, prompt: str, model: str, **kwargs: CallValue) -> Answer:
        kwargs.update(prompt=prompt, model=model)
        return await self._ainvoke("aimage_generation", kwargs)

    async def atranscription(self, file: FileTypes, model: str, **kwargs: CallValue) -> Answer:
        kwargs.update(file=file, model=model)
        return await self._ainvoke("atranscription", kwargs)

    async def aspeech(
        self, model: str,
        input: str,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4819
        voice: str | None = None, **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(model=model, input=input, voice=voice)
        return await self._ainvoke("aspeech", kwargs)

    async def arerank(self, model: str, **kwargs: CallValue) -> Answer:
        kwargs["model"] = model
        return await self._ainvoke("arerank", kwargs)

    def text_completion(
        self, model: str, prompt: str,
        is_retry: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4975
        is_fallback: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4976
        is_async: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4977
        **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(model=model, prompt=prompt)
        return self._invoke("text_completion", kwargs)

    async def atext_completion(
        self, model: str, prompt: str,
        is_retry: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5011
        is_fallback: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5012
        is_async: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5013
        **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(model=model, prompt=prompt)
        return await self._ainvoke("atext_completion", kwargs)

    async def aadapter_completion(
        self, adapter_id: str, model: str,
        is_retry: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5090
        is_fallback: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5091
        is_async: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5092
        **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(adapter_id=adapter_id, model=model)
        return await self._ainvoke("aadapter_completion", kwargs)

    async def abatch_completion(
        self, models: list[str], messages: JsonValue, **kwargs: CallValue,
    ) -> Answers | list[Answers]:
        kwargs.update(models=models, messages=messages)
        with native_errors():
            raw = await self.native_endpoints.acall("abatch_completion", endpoint_request(kwargs))
        match raw:
            case str():
                items = BATCHES.validate_json(raw)
            case bytes() | NativeRouterChatStream() | NativeRouterMessagesStream():
                raise TypeError("abatch_completion requires a JSON list")
        flat: list[Item] = []
        grouped: list[Answers] = []
        for item in items:
            match item:
                case list():
                    grouped.append(batch_result(item))
                case dict():
                    flat.append(item)
        return grouped if grouped else batch_result(flat)

    async def acreate_file(self, model: str, **kwargs: CallValue) -> Answer:
        kwargs["model"] = model
        return await self._ainvoke("acreate_file", kwargs)

    async def avector_store_create(self, model: str | None, **kwargs: CallValue) -> Answer:
        kwargs["model"] = model
        return await self._ainvoke("avector_store_create", kwargs)

    async def acreate_batch(self, model: str, **kwargs: CallValue) -> Answer:
        kwargs["model"] = model
        return await self._ainvoke("acreate_batch", kwargs)

    async def aretrieve_batch(self, model: str | None = None, **kwargs: CallValue) -> Answer:
        kwargs["model"] = model
        return await self._ainvoke("aretrieve_batch", kwargs)

    async def acancel_batch(self, model: str, **kwargs: CallValue) -> Answer:
        kwargs["model"] = model
        return await self._ainvoke("acancel_batch", kwargs)

    async def alist_batches(self, model: str, **kwargs: CallValue) -> Answer:
        kwargs["model"] = model
        return await self._ainvoke("alist_batches", kwargs)
