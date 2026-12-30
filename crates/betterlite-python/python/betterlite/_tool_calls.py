from typing import Final

from betterlite._native import NativeToolCalls

# LiteLLM's one TOOL_CALLS_CACHE per process: the bridge writes it, guardrails and router read it
TOOL_CALLS: Final = NativeToolCalls()
