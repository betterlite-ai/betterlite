import json
from typing import Final, TypeAlias

from pydantic import JsonValue, TypeAdapter, ValidationError

from betterlite._completion.arguments import CallValue
from betterlite._native import NativeError, NativeRouterChatStream, NativeRouterMessagesStream
from betterlite._router import calls
from betterlite._router import endpoint_table as table
from betterlite.types.llms.openai.core.aliases import FileTypes
from betterlite.types.utils import ModelResponse

Item: TypeAlias = calls.ItemFailure | calls.RouterReply
Answers: TypeAlias = list[ModelResponse | Exception]
BATCH_ITEMS: Final[TypeAdapter[list[Item]]] = TypeAdapter(list[Item])
BATCH_GROUPS: Final[TypeAdapter[list[list[Item]]]] = TypeAdapter(list[list[Item]])


def batch_result(items: list[Item]) -> Answers:
    return [
        calls.router_error(NativeError(json.dumps(item))) if "error" in item
        else calls.model_response(item) for item in items]


class RouterEndpoints(table.EndpointTable):
    acreate_assistants = table.Endpoint("assistants", asynchronous=True)
    adelete_assistant = table.Endpoint("assistants", asynchronous=True)
    aget_assistants = table.Endpoint("assistants", asynchronous=True)
    acreate_thread = table.Endpoint("assistants", asynchronous=True)
    aget_thread = table.Endpoint("assistants", asynchronous=True)
    a_add_message = table.Endpoint("assistants", asynchronous=True)
    aget_messages = table.Endpoint("assistants", asynchronous=True)
    arun_thread = table.Endpoint("assistants", asynchronous=True)
    amoderation = table.Endpoint("moderation", asynchronous=True)
    agenerate_content = table.Endpoint(asynchronous=True)
    aadapter_generate_content = table.Endpoint(asynchronous=True)
    aresponses = table.Endpoint(asynchronous=True)
    afile_delete = table.Endpoint(asynchronous=True)
    afile_content = table.Endpoint(asynchronous=True)
    responses = table.Endpoint(asynchronous=False)
    aget_responses = table.Endpoint(asynchronous=True)
    acancel_responses = table.Endpoint(asynchronous=True)
    acompact_responses = table.Endpoint(asynchronous=True)
    adelete_responses = table.Endpoint(asynchronous=True)
    alist_input_items = table.Endpoint(asynchronous=True)
    _arealtime = table.Endpoint(asynchronous=True)
    acreate_realtime_client_secret = table.Endpoint(asynchronous=True)
    arealtime_calls = table.Endpoint(asynchronous=True)
    # ast-grep-ignore: no-long-names
    acreate_realtime_transcription_session = table.Endpoint(asynchronous=True)
    _aresponses_websocket = table.Endpoint(asynchronous=True)
    acreate_fine_tuning_job = table.Endpoint(asynchronous=True)
    acancel_fine_tuning_job = table.Endpoint(asynchronous=True)
    alist_fine_tuning_jobs = table.Endpoint(asynchronous=True)
    aretrieve_fine_tuning_job = table.Endpoint(asynchronous=True)
    afile_list = table.Endpoint("alist_files", asynchronous=True)
    aimage_edit = table.Endpoint(asynchronous=True)
    allm_passthrough_route = table.Endpoint(asynchronous=True)
    avector_store_search = table.Endpoint(asynchronous=True)
    vector_store_search = table.Endpoint(asynchronous=False)
    vector_store_create = table.Endpoint(asynchronous=False)
    avector_store_retrieve = table.Endpoint(asynchronous=True)
    vector_store_retrieve = table.Endpoint(asynchronous=False)
    avector_store_list = table.Endpoint(asynchronous=True)
    vector_store_list = table.Endpoint(asynchronous=False)
    avector_store_update = table.Endpoint(asynchronous=True)
    vector_store_update = table.Endpoint(asynchronous=False)
    avector_store_delete = table.Endpoint(asynchronous=True)
    vector_store_delete = table.Endpoint(asynchronous=False)
    avector_store_file_create = table.Endpoint(asynchronous=True)
    vector_store_file_create = table.Endpoint(asynchronous=False)
    avector_store_file_list = table.Endpoint(asynchronous=True)
    vector_store_file_list = table.Endpoint(asynchronous=False)
    avector_store_file_retrieve = table.Endpoint(asynchronous=True)
    vector_store_file_retrieve = table.Endpoint(asynchronous=False)
    avector_store_file_content = table.Endpoint(asynchronous=True)
    vector_store_file_content = table.Endpoint(asynchronous=False)
    avector_store_file_update = table.Endpoint(asynchronous=True)
    vector_store_file_update = table.Endpoint(asynchronous=False)
    avector_store_file_delete = table.Endpoint(asynchronous=True)
    vector_store_file_delete = table.Endpoint(asynchronous=False)
    generate_content = table.Endpoint(asynchronous=False)
    agenerate_content_stream = table.Endpoint(asynchronous=True)
    generate_content_stream = table.Endpoint(asynchronous=False)
    aocr = table.Endpoint(asynchronous=True)
    ocr = table.Endpoint(asynchronous=False)
    asearch = table.Endpoint(asynchronous=True)
    search = table.Endpoint(asynchronous=False)
    adecisions = table.Endpoint(asynchronous=True)
    decisions = table.Endpoint(asynchronous=False)
    asystemone = table.Endpoint(asynchronous=True)
    systemone = table.Endpoint(asynchronous=False)
    avideo_generation = table.Endpoint(asynchronous=True)
    video_generation = table.Endpoint(asynchronous=False)
    avideo_list = table.Endpoint(asynchronous=True)
    video_list = table.Endpoint(asynchronous=False)
    avideo_status = table.Endpoint(asynchronous=True)
    video_status = table.Endpoint(asynchronous=False)
    avideo_content = table.Endpoint(asynchronous=True)
    video_content = table.Endpoint(asynchronous=False)
    avideo_remix = table.Endpoint(asynchronous=True)
    video_remix = table.Endpoint(asynchronous=False)
    avideo_create_character = table.Endpoint(asynchronous=True)
    video_create_character = table.Endpoint(asynchronous=True)
    avideo_get_character = table.Endpoint(asynchronous=True)
    video_get_character = table.Endpoint(asynchronous=True)
    avideo_edit = table.Endpoint(asynchronous=True)
    video_edit = table.Endpoint(asynchronous=True)
    avideo_extension = table.Endpoint(asynchronous=True)
    video_extension = table.Endpoint(asynchronous=True)
    acreate_container = table.Endpoint(asynchronous=True)
    create_container = table.Endpoint(asynchronous=False)
    alist_containers = table.Endpoint(asynchronous=True)
    list_containers = table.Endpoint(asynchronous=False)
    aretrieve_container = table.Endpoint(asynchronous=True)
    retrieve_container = table.Endpoint(asynchronous=False)
    adelete_container = table.Endpoint(asynchronous=True)
    delete_container = table.Endpoint(asynchronous=False)
    list_container_files = table.Endpoint(asynchronous=True)
    alist_container_files = table.Endpoint(asynchronous=True)
    upload_container_file = table.Endpoint(asynchronous=True)
    aupload_container_file = table.Endpoint(asynchronous=True)
    retrieve_container_file = table.Endpoint(asynchronous=True)
    aretrieve_container_file = table.Endpoint(asynchronous=True)
    delete_container_file = table.Endpoint(asynchronous=True)
    adelete_container_file = table.Endpoint(asynchronous=True)
    # ast-grep-ignore: no-long-names
    retrieve_container_file_content = table.Endpoint(asynchronous=True)
    # ast-grep-ignore: no-long-names
    aretrieve_container_file_content = table.Endpoint(asynchronous=True)
    acreate_skill = table.Endpoint(asynchronous=True)
    alist_skills = table.Endpoint(asynchronous=True)
    aget_skill = table.Endpoint(asynchronous=True)
    adelete_skill = table.Endpoint(asynchronous=True)
    acreate_interaction = table.Endpoint(asynchronous=True)
    create_interaction = table.Endpoint(asynchronous=True)
    aget_interaction = table.Endpoint(asynchronous=True)
    get_interaction = table.Endpoint(asynchronous=True)
    adelete_interaction = table.Endpoint(asynchronous=True)
    delete_interaction = table.Endpoint(asynchronous=True)
    acancel_interaction = table.Endpoint(asynchronous=True)
    cancel_interaction = table.Endpoint(asynchronous=True)
    acreate_agent = table.Endpoint(asynchronous=True)
    create_agent = table.Endpoint(asynchronous=False)
    alist_agents = table.Endpoint(asynchronous=True)
    list_agents = table.Endpoint(asynchronous=False)
    aget_agent = table.Endpoint(asynchronous=True)
    get_agent = table.Endpoint(asynchronous=False)
    adelete_agent = table.Endpoint(asynchronous=True)
    delete_agent = table.Endpoint(asynchronous=False)
    alist_agent_versions = table.Endpoint(asynchronous=True)
    list_agent_versions = table.Endpoint(asynchronous=False)

    def _bound(self, kind: str) -> table.BoundCall:
        return table.BoundCall(self.native_endpoints, kind, kind)

    def embedding(self, model: str,
                  input: JsonValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5866
                  is_async: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5867
                  **kwargs: CallValue) -> table.Answer:
        return self._bound("embedding").sync(model=model, input=input, **kwargs)

    async def aembedding(self, model: str,
                         input: JsonValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5933
                         is_async: bool | None = True,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5934
                         **kwargs: CallValue) -> table.Answer:
        return await self._bound("aembedding").acall(model=model, input=input, **kwargs)

    def image_generation(self, prompt: str, model: str, **kwargs: CallValue) -> table.Answer:
        return self._bound("image_generation").sync(prompt=prompt, model=model, **kwargs)

    async def aimage_generation(self, prompt: str, model: str, **kwargs: CallValue) -> table.Answer:
        return await self._bound("aimage_generation").acall(prompt=prompt, model=model, **kwargs)

    async def atranscription(self, file: FileTypes, model: str,
                             **kwargs: CallValue) -> table.Answer:
        return await self._bound("atranscription").acall(file=file, model=model, **kwargs)

    async def aspeech(self, model: str,
                      input: str,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4819
                      voice: str | None = None, **kwargs: CallValue) -> table.Answer:
        return await self._bound("aspeech").acall(model=model, input=input, voice=voice, **kwargs)

    async def arerank(self, model: str, **kwargs: CallValue) -> table.Answer:
        return await self._bound("arerank").acall(model=model, **kwargs)

    def text_completion(self, model: str, prompt: str,
                        is_retry: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4975
                        is_fallback: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4976
                        is_async: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4977
                        **kwargs: table.TextValue) -> table.Answer:
        arguments = table.text_arguments(kwargs)
        return self._bound("text_completion").sync(model=model, prompt=prompt, **arguments)

    async def atext_completion(self, model: str, prompt: str,
                               is_retry: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5011
                               is_fallback: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5012
                               is_async: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5013
                               **kwargs: table.TextValue) -> table.Answer:
        arguments = table.text_arguments(kwargs)
        return await self._bound("atext_completion").acall(model=model, prompt=prompt, **arguments)

    async def aadapter_completion(self, adapter_id: str, model: str,
                                  is_retry: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5090
                                  is_fallback: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5091
                                  is_async: bool | None = False,  # noqa: ARG002, FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5092
                                  **kwargs: CallValue) -> table.Answer:
        kwargs.update(adapter_id=adapter_id, model=model)
        return await self._bound("aadapter_completion").acall(**kwargs)

    async def abatch_completion(self, models: list[str], messages: JsonValue,
                                **kwargs: CallValue) -> Answers | list[Answers]:
        kwargs.update(models=models, messages=messages)
        with calls.native_errors():
            raw = await self.native_endpoints.acall(
                "abatch_completion", table.endpoint_request(kwargs))
        match raw:
            case str():
                try:
                    items = BATCH_ITEMS.validate_json(raw)
                except ValidationError:
                    return [batch_result(group) for group in BATCH_GROUPS.validate_json(raw)]
                return batch_result(items)
            case bytes() | NativeRouterChatStream() | NativeRouterMessagesStream():
                raise TypeError("abatch_completion requires a JSON list")

    async def acreate_file(self, model: str, **kwargs: CallValue) -> table.Answer:
        return await self._bound("acreate_file").acall(model=model, **kwargs)

    async def avector_store_create(self, model: str | None, **kwargs: CallValue) -> table.Answer:
        return await self._bound("avector_store_create").acall(model=model, **kwargs)

    async def acreate_batch(self, model: str, **kwargs: CallValue) -> table.Answer:
        return await self._bound("acreate_batch").acall(model=model, **kwargs)

    async def aretrieve_batch(self, model: str | None = None, **kwargs: CallValue) -> table.Answer:
        return await self._bound("aretrieve_batch").acall(model=model, **kwargs)

    async def acancel_batch(self, model: str, **kwargs: CallValue) -> table.Answer:
        return await self._bound("acancel_batch").acall(model=model, **kwargs)

    async def alist_batches(self, model: str, **kwargs: CallValue) -> table.Answer:
        return await self._bound("alist_batches").acall(model=model, **kwargs)
