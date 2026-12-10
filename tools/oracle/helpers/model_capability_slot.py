from pathlib import Path

import litellm

__path__ = [str(Path(__file__).with_suffix(""))]

from model_capability_slot.adapter import run

__all__ = ["run"]

litellm.suppress_debug_info = True
