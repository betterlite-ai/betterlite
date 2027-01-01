import builtins as _builtins
import importlib as _importlib
import inspect as _inspect
import sys as _sys
import types as _types

from typing_extensions import override as _override

from betterlite import _native as _native
from betterlite._audio import aspeech as aspeech
from betterlite._audio import atranscription as atranscription
from betterlite._audio import speech as speech
from betterlite._audio import transcription as transcription
from betterlite._cache_ops import *
from betterlite._cost import *
from betterlite._cost_extra import *
from betterlite._embeddings import aembedding as aembedding
from betterlite._embeddings import embedding as embedding
from betterlite._images import aimage_edit as aimage_edit
from betterlite._images import aimage_generation as aimage_generation
from betterlite._images import aimage_variation as aimage_variation
from betterlite._images import image_edit as image_edit
from betterlite._images import image_generation as image_generation
from betterlite._images import image_variation as image_variation
from betterlite._model_info import *
from betterlite._provider import *
from betterlite._rerank import arerank as arerank
from betterlite._rerank import rerank as rerank
from betterlite._router import *
from betterlite._settings.callbacks import *
from betterlite._settings.constant_sets import *
from betterlite._settings.cost import *
from betterlite._settings.env import env_number as _env_number
from betterlite._settings.env import env_settings
from betterlite._settings.env import env_str as _env_str
from betterlite._settings.model_lists import *
from betterlite._settings.params import *
from betterlite._settings.provider_map import *
from betterlite._settings.sets import *
from betterlite._settings.tail import *
from betterlite._settings.thread import *
from betterlite._text import amoderation as amoderation
from betterlite._text import atext_completion as atext_completion
from betterlite._text import moderation as moderation
from betterlite._text import text_completion as text_completion
from betterlite._text.stream import TextCompletionStreamWrapper as TextCompletionStreamWrapper
from betterlite._tokens import *
from betterlite._version import version
from betterlite.assistants.main import *
from betterlite.batches.main import *
from betterlite.budget_manager import *
from betterlite.caching import *
from betterlite.containers.main import *
from betterlite.decisions.main import *
from betterlite.evals.main import *
from betterlite.files._content import file_content_streaming as file_content_streaming
from betterlite.files.main import *
from betterlite.fine_tuning.main import *
from betterlite.ocr.dispatch import aocr as aocr
from betterlite.ocr.dispatch import ocr as ocr
from betterlite.passthrough import (
    allm_passthrough_route as allm_passthrough_route,
)
from betterlite.passthrough import (
    llm_passthrough_route as llm_passthrough_route,
)
from betterlite.rag.main import *
from betterlite.realtime_api.main import *
from betterlite.sandbox.main import *
from betterlite.search.main import asearch as asearch
from betterlite.search.main import search as search
from betterlite.skills.main import *
from betterlite.systemone.main import *
from betterlite.utils import *

# the vector families share call names, so their star lines take submodules with disjoint names
from betterlite.vector_store_files._content import *
from betterlite.vector_stores._manage import *
from betterlite.videos.main import *

_env = env_settings()
request_timeout = _env_number("REQUEST_TIMEOUT", 6000.0, float)
request_timeout_explicitly_set = _env_str("REQUEST_TIMEOUT", "") != ""
litellm_mode = _env.mode
max_tokens = _env.max_tokens
drop_params = _env.drop_params
modify_params = _env.modify_params
use_chat_completions_url_for_anthropic_messages = _env.chat_url  # ast-grep-ignore: no-long-names
route_all_chat_openai_to_responses = _env.route_responses  # ast-grep-ignore: no-long-names
gemini_live_defer_setup = _env.gemini_setup
enable_anthropic_prompt_caching = _env.prompt_caching  # ast-grep-ignore: no-long-names
_anthropic_prompt_caching_ttl_env = _env.ttl_env  # ast-grep-ignore: no-long-names
anthropic_prompt_caching_ttl = _env.ttl
default_soft_budget = _env.default_soft_budget
model_cost_map_url = _env.model_cost_map_url
blog_posts_url = _env.blog_posts_url
anthropic_beta_headers_url = _env.anthropic_beta_headers_url
autorouter_presets_url = _env.autorouter_presets_url

__version__ = version

_FAMILIES = {
    "anthropic": "anthropic_interface",
    "anthropic_interface": "anthropic_interface",
    "google_genai": "google_genai",
    "interactions": "interactions",
    "messages": "messages",
}
_RESPONSE_CALLS = frozenset({
    "acancel_responses",
    "acompact_responses",
    "adelete_responses",
    "aget_responses",
    "alist_input_items",
    "aresponses",
    "aresponses_api_with_mcp",
    "aresponses_with_retries",
    "cancel_responses",
    "compact_responses",
    "delete_responses",
    "get_responses",
    "list_input_items",
    "mock_responses_api_response",
    "responses",
    "responses_with_retries",
})
_CALL_MODULES = {
    **dict.fromkeys(_RESPONSE_CALLS, "responses.main"),
    "agenerate_content": "google_genai",
    "anthropic_messages": "messages",
    "anthropic_messages_handler": "messages",
}


class _Package(_types.ModuleType):
    _calls: dict[str, _types.FunctionType] | None = None

    @property
    def _functions(self) -> dict[str, _types.FunctionType]:
        if self._calls is None:
            self._calls = {}
        return self._calls

    def _resolve_call(self, name: str) -> _types.FunctionType:
        calls = self._functions
        if name not in calls:
            module = _importlib.import_module(f"betterlite.{_CALL_MODULES[name]}")
            calls[name] = dict(_inspect.getmembers(module, _inspect.isfunction))[name]
        return calls[name]

    @_override
    def __dir__(self) -> _builtins.list[str]:
        names = set(super().__dir__())
        names.update(_FAMILIES, _CALL_MODULES)
        return sorted(names)

    @_override
    def __getattr__(self, name: str) -> _types.ModuleType | _types.FunctionType:
        if name in _FAMILIES:
            return _importlib.import_module(f"betterlite.{_FAMILIES[name]}")
        if name in _CALL_MODULES:
            return self._resolve_call(name)
        raise AttributeError(f"module {self.__name__!r} has no attribute {name!r}")

    @property
    def responses(self) -> _types.FunctionType:
        return self._resolve_call("responses")

    @responses.setter
    def responses(self, value: _types.ModuleType | _types.FunctionType) -> None:
        # Import machinery assigns the submodule here even when responses.main is imported first.
        if not _inspect.ismodule(value):
            self._functions["responses"] = value


_sys.modules[__name__].__class__ = _Package
