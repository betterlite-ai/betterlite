import inspect
import json
import re
from collections.abc import Callable, Mapping, Sequence
from copy import deepcopy
from typing import Final, TypeAlias

from pydantic import BaseModel, JsonValue, TypeAdapter
from pydantic_core import to_json

from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._native import NativeRouterCatalog
from betterlite._provider.lookup import inferred_provider
from betterlite._router import settings
from betterlite._router.calls import native_errors
from betterlite._router_types import Deployment, RouterModelGroupAliasItem, RoutingGroup
from betterlite.types.router import CatalogRow, PatternIndex

_Rows: TypeAlias = list[dict[str, JsonValue]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], dict[str, JsonValue]]
_Aliases: TypeAlias = dict[str, str | RouterModelGroupAliasItem]
_Sources: TypeAlias = dict[str, list[CatalogRow]]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
_GROUPS: Final[TypeAdapter[list[RoutingGroup]]] = TypeAdapter(list[RoutingGroup])
_DEPLOYMENT: Final[TypeAdapter[Deployment | None]] = TypeAdapter(Deployment | None)


class AliasSettings(BaseModel):
    model_group_alias: _Aliases | None = None


def _alias_target(item: str | RouterModelGroupAliasItem) -> str:
    match item:
        case str():
            return item
        case Mapping():
            return item["model"]


def _virtual_rows(concrete: _Sources, groups: list[RoutingGroup], aliases: _Aliases) -> _Sources:
    # Group members only ever name concrete deployments, even when another group has that name.
    virtual = {
        group.group_name: [
            row for member in group.models if member in concrete for row in concrete[member]
        ]
        for group in groups if group.group_name not in concrete and group.group_name not in aliases
    }
    targets = concrete | virtual
    for alias, item in aliases.items():
        if (target := _alias_target(item)) in targets:
            virtual[alias] = targets[target]
    return virtual


def _rank(pattern: str) -> tuple[int, int]:
    # Rank the escaped expression, with registration order breaking ties.
    complexity = sum(character in "*+?\\^$|()" for character in pattern)
    return len(pattern), complexity


def _team(row: CatalogRow) -> tuple[str, str] | None:
    info = row["model_info"]
    team, public = info.get("team_id"), info.get("team_public_model_name")
    return None if team is None or public is None else (str(team), str(public))


def _winning_rows(index: PatternIndex, name: str) -> list[CatalogRow]:
    for pattern, rows in index.patterns.items():
        if re.match(pattern, name):
            return rows
    if index.patterns and (provider := inferred_provider(name)) is not None:
        for pattern, rows in index.patterns.items():
            if re.match(pattern, f"{provider}/{name}"):
                return rows
    return []


def _drop_patterns(index: PatternIndex, key: str) -> None:
    index.patterns = {
        pattern: kept
        for pattern, rows in index.patterns.items()
        if (kept := [row for row in rows if row["model_info"]["id"] != key])
    }


def _restore(rows: _Rows, sources: list[CatalogRow]) -> None:
    for row, source in zip(rows, sources, strict=True):
        info = deepcopy(source["model_info"])
        if "access_groups" not in JSON_OBJECT.validate_python(row["model_info"]):
            info.pop("access_groups", None)
        row["model_info"] = info
        # JSON turns session tag tuples into lists even when the lookup only rewrites the model.
        if (tags := source["litellm_params"].get("aws_session_tags")) is not None:
            params = JSON_OBJECT.validate_python(row["litellm_params"])
            row["litellm_params"] = {**params, "aws_session_tags": deepcopy(tags)}


class RouterDeployments:
    model_list: list[CatalogRow]
    pattern_router: PatternIndex
    team_pattern_routers: dict[str, PatternIndex]
    _catalog: NativeRouterCatalog
    _publish: Callable[[str], str]
    _snapshot: Callable[[], str]
    _groups: _Rows | None = None

    def _init_rows(self, rows: list[CatalogRow]) -> None:
        self.model_list = rows
        self.provider_default_deployment_ids: list[str] = []
        # Native startup consumes the environment restriction once it matches.
        self._retained = any("supported_environments" in row["model_info"] for row in rows)

    def _index_rows(self, rows: list[CatalogRow]) -> None:
        names: dict[str, list[int]] = {}
        teams: dict[tuple[str, str], list[int]] = {}
        for position, row in enumerate(rows):
            if name := row["model_name"]:
                names.setdefault(name, []).append(position)
            if (key := _team(row)) is not None:
                teams.setdefault(key, []).append(position)
        self.model_name_to_deployment_indices = names
        self.team_model_to_deployment_indices = teams
        self.team_public_model_names = frozenset(name for _, name in teams)
        self.model_list = rows
        self._groups = None

    def _register_patterns(self, row: CatalogRow) -> None:
        if "*" in row["model_name"]:
            self.pattern_router.add(row["model_name"], row)
            self.provider_default_deployment_ids.append(str(row["model_info"]["id"]))
        if (key := _team(row)) is not None and "*" in key[1]:
            team, public = key
            self.team_pattern_routers.setdefault(team, PatternIndex()).add(public, row)

    def _sort_patterns(self) -> None:
        for index in (self.pattern_router, *self.team_pattern_routers.values()):
            ordered = sorted(index.patterns, key=_rank, reverse=True)
            index.patterns = {key: index.patterns[key] for key in ordered}

    def _edited(self, answer: str, submitted: Deployment | None = None) -> Deployment | None:
        changed = _DEPLOYMENT.validate_json(answer)
        if changed is None:
            return None
        key = str(changed.model_info.id)
        rows, self.model_names, _ = _CATALOG.validate_json(self._catalog.attributes())
        ids = self.model_id_to_deployment_index_map
        removed = ids.pop(key, None)
        retained = self.model_list.copy()
        if removed is not None:
            previous = retained.pop(removed)
            for other, position in ids.items():
                if position > removed:
                    ids[other] = position - 1
            _drop_patterns(self.pattern_router, key)
            for team, index in tuple(self.team_pattern_routers.items()):
                _drop_patterns(index, key)
                if not index.patterns:
                    del self.team_pattern_routers[team]
            if submitted is None:
                changed = Deployment.model_validate(previous)
        if submitted is not None:
            # The native spec mirrors prices from parameters, even on a model_info-only edit.
            row = rows[-1]
            info = submitted.model_info.model_dump(mode="json", exclude_none=True)
            self._retained |= info != row["model_info"]
            row["model_info"] = info
            params = submitted.litellm_params
            if params.aws_session_tags is not None:
                row["litellm_params"].update(params.model_dump(include={"aws_session_tags"}))
                self._retained = True
            changed = Deployment.model_validate(row)
            ids[key] = len(retained)
            retained.append(row)
            self._register_patterns(row)
            self._sort_patterns()
        self._index_rows(retained)
        return changed

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        text = settings.settings_text(inspect.Signature(), model_list=model_list)
        with native_errors():
            self._catalog.set_model_list(json.dumps(JSON_OBJECT.validate_json(text)["model_list"]))
            rows, self.model_names, _ = _CATALOG.validate_json(self._catalog.attributes())
            self._retained = False
            self._index_rows(rows)
            self.model_id_to_deployment_index_map = {
                str(row["model_info"]["id"]): position for position, row in enumerate(rows)
            }
            self.pattern_router, self.team_pattern_routers = PatternIndex(), {}
            for row in rows:
                self._register_patterns(row)
            self._sort_patterns()
        self.get_model_list()

    def add_deployment(self, deployment: Deployment) -> Deployment | None:
        with native_errors():
            payload = deployment.model_dump_json(exclude_none=True)
            return self._edited(self._catalog.add_deployment(payload), deployment)

    def get_deployment(self, model_id: str) -> Deployment | None:
        position = self.model_id_to_deployment_index_map.get(model_id)
        if position is None:
            return None
        return Deployment.model_validate(deepcopy(self.model_list[position]))

    def upsert_deployment(self, deployment: Deployment) -> Deployment | None:
        key = deployment.model_info.id
        previous = self.get_deployment(key) if key is not None else None
        if (
            previous is not None
            and previous.model_name == deployment.model_name
            and previous.litellm_params == deployment.litellm_params
            and previous.model_info == deployment.model_info
        ):
            return None
        payload = deployment.model_dump_json(exclude_none=True)
        with native_errors():
            changed = self._edited(self._catalog.upsert_deployment(payload), deployment)
            if changed is None and previous is not None:
                # Changes visible only in Python still move the deployment to the end.
                self._catalog.delete_deployment(json.dumps(key))
                return self._edited(self._catalog.add_deployment(payload), deployment)
            return changed

    def _sync_aliases(self) -> _Aliases:
        aliases = AliasSettings.model_validate(self, from_attributes=True).model_group_alias
        if JSON_OBJECT.validate_json(self._snapshot())["model_group_alias"] != aliases:
            self._publish(to_json((("model_group_alias", aliases),)).decode())
        return _Aliases() if aliases is None else aliases

    def _named_sources(
        self, name: str, team: str | None, concrete: _Sources, virtual: _Sources,
    ) -> list[CatalogRow]:
        teams = self.team_model_to_deployment_indices
        indices = teams.get((team, name)) if team is not None else None
        public: list[CatalogRow] = [self.model_list[index] for index in indices] if indices else []
        if not public and name in concrete:
            public = [
                row for row in concrete[name]
                if team is None or row["model_info"].get("team_id") in (None, team)
            ]
        if name in virtual:
            public.extend(virtual[name])
        if public:
            return public
        matched = _winning_rows(self.pattern_router, name)
        if team is not None and team in self.team_pattern_routers:
            return matched + _winning_rows(self.team_pattern_routers[team], name)
        return matched

    def _restore_metadata(
        self, rows: _Rows, aliases: _Aliases, name: str | None, team: str | None,
    ) -> None:
        concrete = {
            key: [self.model_list[index] for index in indices]
            for key, indices in self.model_name_to_deployment_indices.items()
        }
        settings_view = JSON_OBJECT.validate_json(self._snapshot())
        groups = _GROUPS.validate_python(settings_view["routing_groups"])
        virtual = _virtual_rows(concrete, groups, aliases)
        if name is not None:
            _restore(rows, self._named_sources(name, team, concrete, virtual))
            return
        end = len(rows) - len(self.model_list)
        _restore(rows[end:], self.model_list)
        # Native listing already filters hidden aliases and orders the group rows.
        displayed: dict[str, _Rows] = {}
        for item in rows[:end]:
            displayed.setdefault(str(item["model_name"]), []).append(item)
        for key, items in displayed.items():
            _restore(items, virtual[key])

    def get_model_list(self, model_name: str | None = None, team_id: str | None = None) -> _Rows:
        with native_errors():
            aliases = self._sync_aliases()
            data = self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
            rows = _ROWS.validate_json(data)
            if rows and self._retained:
                self._restore_metadata(rows, aliases, model_name, team_id)
        if model_name is not None:
            return rows
        end = len(rows) - len(self.model_list)
        order = {name: _Rows() for name in aliases}
        groups: _Rows = []
        for row in rows[:end]:
            (order[key] if (key := str(row["model_name"])) in order else groups).append(row)
        if self._groups is None:
            self._groups = groups
        return [row for group in order.values() for row in group] + self._groups + rows[end:]

    def get_model_names(self, team_id: str | None = None) -> list[str]:
        names: list[str] = []
        for row in self.get_model_list():
            if not (info := JSON_OBJECT.validate_python(row["model_info"])).get("team_id"):
                names.append(str(row["model_name"]))
            elif info["team_id"] == team_id and (public := info.get("team_public_model_name")):
                names.append(str(public))
        return names
