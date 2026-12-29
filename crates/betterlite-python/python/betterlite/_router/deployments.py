import inspect
import json
from collections import Counter
from collections.abc import Callable, Mapping, Sequence
from copy import deepcopy
from typing import Final, TypeAlias

from pydantic import BaseModel, JsonValue, TypeAdapter
from pydantic_core import to_json

from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._native import NativeRouterCatalog
from betterlite._router import settings
from betterlite._router.calls import native_errors
from betterlite.types.router import CatalogRow, Deployment, RouterModelGroupAliasItem

_Rows: TypeAlias = list[dict[str, JsonValue]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], dict[str, JsonValue]]
_Aliases: TypeAlias = dict[str, str | RouterModelGroupAliasItem]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
DEPLOYMENT: Final[TypeAdapter[Deployment | None]] = TypeAdapter(Deployment | None)


class AliasSettings(BaseModel):
    model_group_alias: _Aliases | None = None


class RouterDeployments:
    model_list: list[CatalogRow]
    _catalog: NativeRouterCatalog
    _publish: Callable[[str], str]
    _snapshot: Callable[[], str]
    _groups: _Rows | None = None

    def _init_rows(self, rows: list[CatalogRow]) -> None:
        self.model_list = rows
        # Native startup consumes the environment restriction once it matches.
        counts = Counter(str(row["model_info"]["id"]) for row in rows)
        self._retained: dict[str, CatalogRow] = {}
        for row in rows:
            info = row["model_info"]
            key = str(info["id"])
            if counts[key] != 1 or "*" in row["model_name"]:
                continue
            if "supported_environments" in info:
                self._retained[key] = row

    def _refresh_rows(self) -> None:
        rows, self.model_names, _ = _CATALOG.validate_json(self._catalog.attributes())
        for index, row in enumerate(rows):
            if (saved := self._retained.get(str(row["model_info"]["id"]))) is not None:
                rows[index] = saved
        self.model_list = rows
        self._groups = None

    def _edited(self, answer: str, *, deleted: bool = False) -> Deployment | None:
        changed = DEPLOYMENT.validate_json(answer)
        if changed is None:
            return None
        saved = self._retained.pop(str(changed.model_info.id), None)
        self._refresh_rows()
        if deleted and saved is not None:
            return Deployment.model_validate(saved)
        return changed

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        text = settings.settings_text(inspect.Signature(), model_list=model_list)
        with native_errors():
            self._catalog.set_model_list(json.dumps(JSON_OBJECT.validate_json(text)["model_list"]))
            self._retained.clear()
            self._refresh_rows()
        self.get_model_list()

    def add_deployment(self, deployment: Deployment) -> Deployment | None:
        with native_errors():
            payload = deployment.model_dump_json(exclude_none=True)
            return self._edited(self._catalog.add_deployment(payload))

    def upsert_deployment(self, deployment: Deployment) -> Deployment | None:
        key = deployment.model_info.id
        saved = self._retained.get(key) if key is not None else None
        if saved is not None:
            previous = Deployment.model_validate(saved)
            if (
                previous.model_name == deployment.model_name
                and previous.litellm_params == deployment.litellm_params
                and previous.model_info == deployment.model_info
            ):
                return None
        payload = deployment.model_dump_json(exclude_none=True)
        with native_errors():
            changed = self._edited(self._catalog.upsert_deployment(payload))
            if changed is None and saved is not None:
                # Removing only the consumed restriction still moves the deployment to the end.
                self._catalog.delete_deployment(json.dumps(key))
                return self._edited(self._catalog.add_deployment(payload))
            return changed

    def _sync_aliases(self) -> _Aliases:
        aliases = AliasSettings.model_validate(self, from_attributes=True).model_group_alias
        if JSON_OBJECT.validate_json(self._snapshot())["model_group_alias"] != aliases:
            self._publish(to_json((("model_group_alias", aliases),)).decode())
        return _Aliases() if aliases is None else aliases

    def get_model_list(
        self, model_name: str | None = None, team_id: str | None = None,
    ) -> _Rows:
        with native_errors():
            aliases = self._sync_aliases()
            data = self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
            rows = _ROWS.validate_json(data)
        end = len(rows) - len(self.model_list) if model_name is None else 0
        if self._retained:
            for row in rows[end:]:
                info = JSON_OBJECT.validate_python(row["model_info"])
                saved = self._retained.get(str(info["id"]))
                if saved is not None and saved["model_name"] == row["model_name"]:
                    row["model_info"] = deepcopy(saved["model_info"])
        if model_name is not None:
            return rows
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
