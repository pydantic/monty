# Moving average of 50,000 floats over a window of 20, kept as a running sum.
# The loop reads two items of one list, appends to another and divides.


def moving_average(values, window):
    out = []
    running = 0.0
    for i in range(len(values)):
        running += values[i]
        if i >= window:
            running -= values[i - window]
            out.append(running / window)
        else:
            out.append(running / (i + 1))
    return out


values = [((i * 31) % 1_000) / 10.0 for i in range(50_000)]
averages = moving_average(values, 20)
for _ in range(4):
    averages = moving_average(values, 20)
assert len(averages) == 50_000
assert averages[10] == 15.5
assert abs(averages[-1] - 67.45) < 1e-6
