# The Barnes-Hut distance calculation follows each position twice for eight field reads per pair.


class Point:
    def __init__(self, x: float, y: float) -> None:
        self.x = x
        self.y = y


class Particle:
    def __init__(self, x: float, y: float) -> None:
        self.position = Point(x, y)


def sum_squared_distances() -> float:
    p1 = Particle(1.0, 6.0)
    p2 = Particle(4.0, 2.0)
    total = 0.0
    for _ in range(1_000):
        dx = p1.position.x - p2.position.x
        dy = p1.position.y - p2.position.y
        total += dx * dx + dy * dy
    return total


assert sum_squared_distances() == 25_000.0
