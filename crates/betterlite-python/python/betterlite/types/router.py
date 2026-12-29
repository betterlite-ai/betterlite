import os
import re
from collections import defaultdict, deque
from collections.abc import Iterator, Sequence
from copy import deepcopy
from typing import Final

from pydantic import ConfigDict, JsonValue, TypeAdapter, with_config
from typing_extensions import TypedDict

import betterlite
from betterlite import _router_types
from betterlite._completion.arguments import JSON_OBJECT as _FIELDS
from betterlite._custom_routing import CustomRoutingStrategyBase
from betterlite._router.settings import deployment_id, ptu_pricing
from betterlite._router_types import *  # noqa: F403  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/router.py#L890
from betterlite._settings import sets
from betterlite.exceptions import ModelNotMappedError
from betterlite.types.utils.pricing import CustomPricingLiteLLMParams

__all__: list[str] = ["CustomRoutingStrategyBase"]
__all__ += _router_types.__all__

@with_config(ConfigDict(extra="allow"))
class CatalogRow(TypedDict):
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: dict[str, JsonValue]

class _CatalogInput(TypedDict, total=False):
    model_list: list[dict[str, JsonValue]]
    generated_ids: list[str | None] | None

_INPUT: Final[TypeAdapter[_CatalogInput]] = TypeAdapter(_CatalogInput)
_ROW: Final[TypeAdapter[CatalogRow]] = TypeAdapter(CatalogRow)
_TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
_ENVIRONMENTS: Final[TypeAdapter[list[str]]] = TypeAdapter(list[str])
_SHARED_FIELDS: Final = frozenset({
    "supports_system_messages", "supports_response_schema", "supports_vision",
    "supports_function_calling", "supports_tool_choice", "supports_assistant_prefill",
    "supports_prompt_caching", "supports_prompt_cache_breakpoint",
    "supports_thinking_cache_preservation", "supports_computer_use", "supports_audio_input",
    "supports_embedding_image_input", "supports_audio_output", "supports_pdf_input",
    "supports_native_streaming", "supports_native_structured_output",
    "supports_parallel_function_calling", "supports_web_search", "supports_reasoning",
    "supports_adaptive_thinking", "supports_legacy_thinking", "thinking_always_on",
    "supports_tool_search", "supports_mid_conversation_system", "supports_url_context",
    "supports_none_reasoning_effort", "supports_minimal_reasoning_effort",
    "supports_low_reasoning_effort", "supports_xhigh_reasoning_effort",
    "supports_max_reasoning_effort", "reasoning_effort_levels", "default_reasoning_effort",
    "supports_output_config", "supports_image_size", "supports_anthropic_thinking_payload",
    "supports_anthropic_compaction", "supported_audio_formats", "vertex_ai_audio_api",
    "bedrock_output_config_effort_ceiling", "bedrock_converse_supports_strict_tools", "key",
    "max_tokens", "max_input_tokens", "max_output_tokens", "prompt_cache_min_tokens",
    "web_search_billing_unit", "litellm_provider", "mode", "supported_endpoints",
    "use_openai_responses_path", "tpm", "rpm", "provider_specific_entry", "uses_embed_content",
})
_CACHE_RATES: Final = (
    "cache_creation_input_token_cost", "cache_creation_input_token_cost_above_1hr",
    "cache_creation_input_token_cost_above_200k_tokens", "cache_read_input_token_cost",
    "cache_read_input_token_cost_above_200k_tokens",
)
_SERVICE_TIERS: Final = ("_flex", "_balanced", "_priority", "_ultrafast")
_PROVIDERS: Final = {
    "openai": sets.open_ai_chat_completion_models, "cohere": sets.cohere_models,
    "text-completion-openai": sets.open_ai_text_completion_models,
    "anthropic": sets.anthropic_models, "openrouter": sets.openrouter_models,
    "vercel_ai_gateway": sets.vercel_ai_gateway_models, "edenai": sets.edenai_models,
    "vertex_ai-text-models": sets.vertex_text_models,
    "vertex_ai-chat-models": sets.vertex_chat_models,
    "vertex_ai-code-text-models": sets.vertex_code_text_models,
    "vertex_ai-code-chat-models": sets.vertex_code_chat_models,
    "ai21": sets.ai21_models, "nlp_cloud": sets.nlp_cloud_models, "bedrock": sets.bedrock_models,
    "aleph_alpha": sets.aleph_alpha_models, "novita": sets.novita_models,
}

def _lookup(model: str, provider: str | None = None) -> dict[str, JsonValue]:
    try:
        return betterlite.get_model_info(model, provider)
    except ModelNotMappedError:
        return {}

def _raw_entry(key: JsonValue) -> dict[str, JsonValue]:
    stored = None if key is None else betterlite.model_cost.get(_TEXT.validate_python(key))
    return {} if stored is None else _FIELDS.validate_python(stored)

def _register(key: str, fields: dict[str, JsonValue], view: dict[str, JsonValue]) -> None:
    provider = fields.get("litellm_provider")
    models = None if provider is None else _PROVIDERS.get(_TEXT.validate_python(provider))
    if models is not None:
        models.add(key.split("/", 1)[-1] if provider == "openrouter" else key)
    canonical = view.get("key")
    mapped = _TEXT.validate_python(canonical) if canonical is not None else key
    if mapped in betterlite.model_cost:
        key = mapped
    raw = _raw_entry(key)
    # A lookup projects zero rates onto sparse entries. Only real rates belong in the catalog.
    merged = {**raw, **view}
    for rate in ("input_cost_per_token", "output_cost_per_token"):
        if rate not in raw:
            merged.pop(rate, None)
    if merged.get("litellm_provider") is None:
        merged.pop("litellm_provider", None)
    for name, value in fields.items():
        match raw.get(name), value:
            case dict() as old, dict():
                merged[name] = _FIELDS.validate_python(old) | _FIELDS.validate_python(value)
            case object():
                merged[name] = value
    betterlite.model_cost[key] = merged

def _inherit_rates(
    payload: dict[str, JsonValue], view: dict[str, JsonValue],
    base: JsonValue, provider: str | None,
) -> None:
    rates = ("input_cost_per_token", "input_cost_per_second", "cost_per_second", "tiered_pricing")
    if payload.get("off_peak_pricing") and not any(field in payload for field in rates):
        inherited = _raw_entry(view.get("key"))
        payload.update({
            key: val for key, val in inherited.items() if val is not None and key not in payload
        })
    if "input_cost_per_token" in payload:
        missing = set(_CACHE_RATES).difference(payload)
        payload.update({name: view[name] for name in missing if view.get(name) is not None})
    priced = "input_cost_per_token" in payload or "output_cost_per_token" in payload
    if priced and not ptu_pricing(payload):
        source = _lookup(_TEXT.validate_python(base), provider) if base else view
        for field, value in _raw_entry(source.get("key")).items():
            if value is not None and field.endswith(_SERVICE_TIERS):
                payload.setdefault(field, value)
    match payload.get("tiered_pricing"):
        case list() as tiers if view.get("output_cost_per_token"):
            if any("output_cost_per_token" not in _FIELDS.validate_python(tier) for tier in tiers):
                payload.setdefault("output_cost_per_token", view["output_cost_per_token"])
        case str() | int() | float() | list() | dict() | None:
            pass

def _zero_pricing(params: dict[str, JsonValue]) -> None:
    rates = set(_router_types.SPECIAL_MODEL_INFO_PARAMS).union({
        "cache_creation_input_token_cost_above_1hr",
        "cache_creation_input_token_cost_above_200k_tokens",
        "cache_read_input_token_cost_above_200k_tokens", "google_maps_grounding_cost_per_query",
    })
    declared = params.keys() & CustomPricingLiteLLMParams.model_fields.keys()
    rates.update(key for key in declared if "cost" in key)
    params.update(dict.fromkeys(rates, 0.0))
    params["tiered_pricing"] = []
    params["search_context_cost_per_query"] = {
        f"search_context_size_{size}": 0.0 for size in ("low", "medium", "high")
    }

def _price_model(info: dict[str, JsonValue], params: dict[str, JsonValue],
                 model_id: str) -> dict[str, JsonValue]:
    model = _TEXT.validate_python(params["model"])
    provider = params.get("custom_llm_provider")
    prefix = _TEXT.validate_python(provider) if provider is not None else None
    backend = model if prefix is None else f"{prefix}/{model}"
    view = _lookup(model, prefix)
    if info.get("db_model") is not True and ptu_pricing(info):
        _zero_pricing(params)
    prices = CustomPricingLiteLLMParams.model_validate(params)
    payload = {**info, **prices.model_dump(mode="json", exclude_none=True)}
    base = info.get("base_model") or params.get("base_model")
    _inherit_rates(payload, view, base, prefix)
    if model.startswith("auto_router/"):
        payload = CustomPricingLiteLLMParams.strip_custom_pricing_fields(payload)
    _register(model_id, payload, _lookup(model_id) if model_id in betterlite.model_cost else {})
    shared = {key: value for key, value in payload.items() if key in _SHARED_FIELDS}
    mode = _raw_entry(backend).get("mode")
    downgrade = mode == "responses" and shared.get("mode") == "chat"
    if mode is not None and (downgrade or shared.get("mode") is None):
        shared["mode"] = mode
    _register(backend, shared, view)
    if "responses/" in backend:
        alias = backend.replace("responses/", "")
        _register(alias, shared, _lookup(alias))
    return payload

def _resolve_source(source: JsonValue) -> None:
    match source:
        case {"parameters": dict() as fields}:
            for key in ("endpoint", "key"):
                value: JsonValue = fields.get(key)
                match value:
                    case str() if value.startswith("os.environ/"):
                        raw = os.environ.get(value.removeprefix("os.environ/"))
                        fields[key] = "" if raw is None else raw
                    case str() | int() | float() | list() | dict() | None:
                        pass
        case str() | int() | float() | list() | dict() | None:
            pass

def _active(info: dict[str, JsonValue]) -> bool:
    if (supported := info.get("supported_environments")) is None:
        return True
    environments = _ENVIRONMENTS.validate_python(supported)
    environment = os.environ.get("LITELLM_ENVIRONMENT")
    if environment is None or environment not in _router_types.VALID_LITELLM_ENVIRONMENTS:
        raise ValueError("A valid LITELLM_ENVIRONMENT is required for supported_environments")
    if not set(environments).issubset(_router_types.VALID_LITELLM_ENVIRONMENTS):
        raise ValueError("Invalid supported_environments entry")
    return environment in environments

def _specificity(pattern: str) -> tuple[int, int]:
    complexity = sum(pattern.count(char) for char in "*+?\\^$|()")
    return len(pattern), complexity

class PatternIndex:
    def __init__(self) -> None:
        self.patterns: dict[str, list[CatalogRow]] = {}

    def add(self, name: str, row: CatalogRow) -> None:
        pattern = re.escape(name).replace(r"\*", "(.*)")
        self.patterns.setdefault(pattern, []).append(deepcopy(row))

def restore_env(rows: Sequence[CatalogRow | dict[str, JsonValue]], saved: list[CatalogRow]) -> None:
    env = "supported_environments"
    retained: defaultdict[tuple[str, str], deque[JsonValue]] = defaultdict(deque[JsonValue])
    for info in (deployment["model_info"] for deployment in saved):
        retained[str(info["id"]), str(info.get("team_id"))].append(info.get(env))
    for row in rows:
        info = _FIELDS.validate_python(row["model_info"])
        if values := retained[str(info["id"]), str(info.get("team_id"))]:
            if values[0] is not None:
                row["model_info"] = {**info, env: values[0]}
            values.rotate(-1)

class DeploymentCatalog:
    def __init__(self, settings: str) -> None:
        self.rows: list[CatalogRow] = []
        self.names: set[str] = set()
        self.models: list[str] = []
        self.by_id: dict[str, int] = {}
        self.by_name: dict[str, list[int]] = {}
        self.by_team: dict[tuple[str, str], list[int]] = {}
        self.pattern_ids: list[str] = []
        self.patterns = PatternIndex()
        self.team_patterns: dict[str, PatternIndex] = {}
        entries = (source := _INPUT.validate_json(settings)).get("model_list")
        ids = iter(keys if (keys := source.get("generated_ids")) is not None else ())
        used = 0 if entries is None else sum(self._expand(row, ids) for row in entries)
        if keys is not None and used != len(keys):
            raise ValueError("Expected one generated_ids item per native deployment entry")
        for index in (self.patterns, *self.team_patterns.values()):
            ordered = sorted(index.patterns, key=_specificity, reverse=True)
            index.patterns = {key: index.patterns[key] for key in ordered}

    def _expand(self, entry: dict[str, JsonValue], ids: Iterator[str | None]) -> int:
        self.names.add(group := _TEXT.validate_python(entry.pop("model_name")))
        params = _FIELDS.validate_python(entry.pop("litellm_params"))
        raw_info, first = entry.pop("model_info", None), next(ids, None)
        info: dict[str, JsonValue] = {} if raw_info is None else _FIELDS.validate_python(raw_info)
        if "id" not in info:
            info["id"] = deployment_id(group, params) if first is None else first
        shared = info["id"]
        fields: dict[str, JsonValue] = {key: val for key, val in info.items() if val is not None}
        match organizations := [params.get("organization")]:
            case [list() as names]:
                organizations = names
            case object():
                pass
        for organization_index, name in enumerate(organizations):
            uid = shared if shared is not None else next(ids, None) if organization_index else first
            model_id = _TEXT.validate_python(_router_types.ModelInfo().id if uid is None else uid)
            expanded: dict[str, JsonValue] = {**params, "organization": name}
            row_info, fields = {**fields, "id": model_id}, _price_model(fields, expanded, model_id)
            if not _active(row_info):
                continue
            for key in ("rpm", "tpm"):
                if key in entry and expanded.get(key) is None:
                    expanded[key] = entry[key]
            self._append(_router_types.Deployment(
                model_name=group, model_info=row_info,
                litellm_params=_router_types.LiteLLM_Params.model_validate(expanded), **entry,
            ))
        return max(1, len(organizations)) if shared is None else 1

    def _append(self, deployment: _router_types.Deployment) -> None:
        index = len(self.rows)
        row = _ROW.validate_python(deployment.to_json(exclude_none=True, mode="json"))
        self.rows.append(row)
        self.models.append(deployment.litellm_params.model)
        self.by_name.setdefault(group := deployment.model_name, []).append(index)
        if (info := deployment.model_info).id is not None:
            self.by_id[info.id] = index
            if "*" in group:
                self.pattern_ids.append(info.id)
                self.patterns.add(group, row)
        if info.team_id is not None and info.team_public_model_name is not None:
            key = info.team_id, info.team_public_model_name
            self.by_team.setdefault(key, []).append(index)
            if "*" in info.team_public_model_name:
                patterns = self.team_patterns.setdefault(info.team_id, PatternIndex())
                patterns.add(info.team_public_model_name, row)
        match row["litellm_params"].get("dataSources"):
            case list() as sources:
                for source in sources:
                    _resolve_source(source)
            case str() | int() | float() | dict() | None:
                pass
