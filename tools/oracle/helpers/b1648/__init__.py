from .fixtures.records import Answer, Input
from .fixtures.world import World


def run(input_value: Input) -> Answer:
    with World(input_value) as world:
        responses = [world.step(step) for step in input_value["steps"]]
        return world.finish(responses)
