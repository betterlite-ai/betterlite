from typing import NotRequired, TypedDict

import litellm
from litellm.proxy.common_utils import model_listing_utils
from litellm.router import Router
from litellm.types.proxy.model_listing import ModelInfoResponse
from pydantic import JsonValue


class ModelRow(TypedDict):
    model_name: str
    litellm_params: NotRequired[dict[str, JsonValue] | None]
    model_info: NotRequired[dict[str, JsonValue] | None]
    max_input_tokens: NotRequired[float | None]


class Input(TypedDict):
    operation: str
    model_list: NotRequired[list[ModelRow]]
    model_names: NotRequired[list[str]]
    available_models: NotRequired[list[str]]
    model_id: NotRequired[str]
    use_team_public_model_name: NotRequired[bool]
    key_aliases: NotRequired[JsonValue]
    team_aliases: NotRequired[JsonValue]
    model_alias_map: NotRequired[dict[str, str]]
    key_team_id: NotRequired[str | None]
    listed_team_id: NotRequired[str | None]
    entries: NotRequired[list[tuple[str, str]]]
    listed: NotRequired[list[str]]
    headers: NotRequired[dict[str, str]]
    routing_names: NotRequired[list[str]]


class EntriesAnswer(TypedDict):
    entries: list[list[str]]


class ModelIdAnswer(TypedDict):
    model_id: str


class AliasesAnswer(TypedDict):
    targets: dict[str, str | None]
    entries: list[list[str]]


class DisplayNamesAnswer(TypedDict):
    display_names: dict[str, str]


class ViewIdsAnswer(TypedDict):
    is_claude_code_client: bool
    view_ids: dict[str, str]


Answer = EntriesAnswer | ModelIdAnswer | AliasesAnswer | DisplayNamesAnswer | ViewIdsAnswer


def model_rows(input_value: Input) -> list[ModelRow]:
    rows = input_value.get("model_list")
    if rows is None:
        return []
    return rows


def model_names_of(input_value: Input) -> list[str]:
    names = input_value.get("model_names")
    if names is None:
        return []
    return names


def entries_of(input_value: Input) -> list[tuple[str, str]]:
    entries = input_value.get("entries")
    if entries is None:
        return []
    return entries


def model_rows_json(rows: list[ModelRow]) -> list[dict[str, JsonValue]]:
    model_list: list[dict[str, JsonValue]] = []
    for row in rows:
        params_value = row.get("litellm_params")
        params: dict[str, JsonValue] = {} if params_value is None else params_value
        info_value = row.get("model_info")
        info: dict[str, JsonValue] = {} if info_value is None else info_value
        model_list.append(
            {
                "model_name": row["model_name"],
                "litellm_params": params,
                "model_info": info,
            }
        )
    return model_list


def router_for(input_value: Input) -> Router:
    rows = model_rows(input_value)
    return Router(model_list=model_rows_json(rows))


def team_settings(input_value: Input) -> dict[str, bool]:
    enabled = input_value.get("use_team_public_model_name")
    if enabled is None:
        return {}
    return {"use_team_public_model_name": enabled}


def team_public_names_answer(input_value: Input) -> EntriesAnswer:
    router = router_for(input_value)
    entries = model_listing_utils.TeamModelNameTranslator.listing_entries(
        model_names_of(input_value),
        router,
        team_settings(input_value),
    )
    rows: list[list[str]] = []
    for response_id, lookup_id in entries:
        rows.append([response_id, lookup_id])
    return {"entries": rows}


def resolve_public_name_answer(input_value: Input) -> ModelIdAnswer:
    router = router_for(input_value)
    model_id = input_value.get("model_id")
    model_id_value = "" if model_id is None else model_id
    available = input_value.get("available_models")
    available_models: list[str] = [] if available is None else available
    resolved = model_listing_utils.TeamModelNameTranslator.resolve_public_name(
        model_id_value,
        available_models,
        router,
        team_settings(input_value),
    )
    return {"model_id": resolved}


def caller_aliases_answer(input_value: Input) -> AliasesAnswer:
    alias_maps = input_value.get("model_alias_map")
    aliases_map: dict[str, str] = {} if alias_maps is None else alias_maps
    litellm.model_alias_map = aliases_map
    aliases = model_listing_utils.caller_alias_maps(
        input_value.get("key_aliases"),
        input_value.get("team_aliases"),
        input_value.get("key_team_id"),
        input_value.get("listed_team_id"),
    )
    listed_value = input_value.get("listed")
    listed: list[str] = [] if listed_value is None else listed_value
    targets: dict[str, str | None] = {}
    for name in model_names_of(input_value):
        targets[name] = model_listing_utils.alias_target(name, aliases, listed)
    rows: list[list[str]] = []
    for response_id, lookup_id in model_listing_utils.alias_listing_entries(
        entries_of(input_value), aliases
    ):
        rows.append([response_id, lookup_id])
    return {"targets": targets, "entries": rows}


def display_names_answer(input_value: Input) -> DisplayNamesAnswer:
    router = router_for(input_value)
    names = model_listing_utils.configured_display_names(entries_of(input_value), router)
    return {"display_names": dict(names)}


def claude_code_view_ids_answer(input_value: Input) -> ViewIdsAnswer:
    rows: list[ModelInfoResponse] = []
    for row in model_rows(input_value):
        view: ModelInfoResponse = {
            "id": row["model_name"],
            "object": "model",
            "created": 0,
            "owned_by": "betterlite",
        }
        max_tokens = row.get("max_input_tokens")
        if max_tokens is not None:
            view["max_input_tokens"] = int(max_tokens)
        rows.append(view)
    headers_value = input_value.get("headers")
    headers: dict[str, str] = {} if headers_value is None else headers_value
    routing_value = input_value.get("routing_names")
    routing_names: list[str] = [] if routing_value is None else routing_value
    selected = model_listing_utils.is_claude_code_client(headers)
    view_ids = model_listing_utils.claude_code_view_ids(rows, headers, routing_names)
    return {"is_claude_code_client": selected, "view_ids": dict(view_ids)}


def run(input_value: Input) -> Answer:
    litellm.suppress_debug_info = True
    operation = input_value["operation"]
    if operation == "team_public_names":
        return team_public_names_answer(input_value)
    if operation == "resolve_public_name":
        return resolve_public_name_answer(input_value)
    if operation == "caller_aliases":
        return caller_aliases_answer(input_value)
    if operation == "display_names":
        return display_names_answer(input_value)
    if operation == "claude_code_view_ids":
        return claude_code_view_ids_answer(input_value)
    raise ValueError(f"unknown operation: {operation}")
