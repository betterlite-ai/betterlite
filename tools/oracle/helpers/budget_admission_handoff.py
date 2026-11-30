import contextlib
import io
from typing import Final, NotRequired, TypedDict

import litellm
from litellm.proxy.auth import user_api_key_auth
from litellm.types.router import Deployment, LiteLLM_Params
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from auth_pricing import RouterFixture, ScriptedRouter


class Call(TypedDict):
    route: str
    router: RouterFixture
    body: NotRequired[dict[str, JsonValue]]
    team_id: NotRequired[str]


class Input(TypedDict):
    calls: list[Call]


MODEL_INFO: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


# get_cache_prediction_deployments resolves each id through Router.get_deployment, which reads the group of a row get_model_list returned
class ScriptedDeploymentRouter(ScriptedRouter):
    @override
    def get_deployment(self, model_id: str) -> Deployment | None:
        for group, rows in self.deployments.items():
            for row in rows:
                info = row.get("model_info")
                if info is None:
                    continue
                fields = MODEL_INFO.validate_python(info)
                if fields.get("id") != model_id:
                    continue
                return Deployment(
                    model_name=group,
                    litellm_params=LiteLLM_Params(model=group),
                    model_info=fields,
                )
        return None


def install_world(call: Call) -> None:
    given_cost = call["router"].get("costs")
    costs: dict[str, dict[str, JsonValue]] = {} if given_cost is None else given_cost
    litellm.model_cost = costs


def answer(call: Call) -> JsonValue:
    install_world(call)
    router = ScriptedDeploymentRouter(call["router"])
    body = call.get("body")
    request_data: dict[str, JsonValue] = {} if body is None else body
    skip = user_api_key_auth._should_skip_budget_checks(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3205-L3221
        request_data=request_data,
        route=call["route"],
        request=None,
        llm_router=router,
        team_id=call.get("team_id"),
    )
    return {"skip": skip}


def answer_calls(calls: list[Call]) -> JsonValue:
    answers: list[JsonValue] = []
    for call in calls:
        try:
            answers.append({"ok": True, "value": answer(call)})
        except Exception:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3205-L3221
            answers.append({"ok": False})
    return answers


def run(input_value: Input) -> JsonValue:
    # LiteLLM resolves sys.stdout at emit time, so records below WARNING would precede the answer
    with contextlib.redirect_stdout(io.StringIO()):
        return answer_calls(input_value["calls"])
