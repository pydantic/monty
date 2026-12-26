# Read the same instance field 10,000 times. Unroll to amortize loop overhead.


class Box:
    def __init__(self, value: int) -> None:
        self.value = value


def read_field(box: Box) -> int:
    result = 0
    for _ in range(2_500):
        box.value
        box.value
        box.value
        result = box.value
    return result


assert read_field(Box(42)) == 42
