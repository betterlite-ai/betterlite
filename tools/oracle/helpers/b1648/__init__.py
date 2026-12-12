import litellm

from .fixtures.records import Answer, Input
from .fixtures.world import World

litellm.suppress_debug_info = True


def run(input_value: Input) -> Answer:
    with World(input_value) as world:
        responses = [world.step(step) for step in input_value["steps"]]
        return world.finish(responses)
