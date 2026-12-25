from typing import Literal, TypeAlias, TypedDict

import litellm
from litellm.proxy.pass_through_endpoints import llm_passthrough_endpoints as endpoint_module


class SuffixCall(TypedDict):
    function: Literal["publisher_model_suffix"]
    model: str


class RewriterCall(TypedDict):
    function: Literal["setup_rewriter"]
    project: str
    location: str
    setup_model: str


Input: TypeAlias = SuffixCall | RewriterCall


def rewritten(call: RewriterCall) -> str | None:
    rewriter = endpoint_module._build_vertex_live_setup_model_rewriter(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3588-L3609
        call["project"], call["location"], None
    )
    if rewriter is None:
        return None
    return rewriter(call["setup_model"])


def run(input_value: Input) -> str | None:
    litellm.suppress_debug_info = True
    match input_value["function"]:
        case "publisher_model_suffix":
            return endpoint_module._vertex_publisher_model_suffix(input_value["model"])  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3538-L3548
        case "setup_rewriter":
            return rewritten(input_value)
