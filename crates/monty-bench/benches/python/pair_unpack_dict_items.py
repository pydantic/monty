payload = [10]
rows = {key: payload for key in range(4096)}

total = 0
for _ in range(20):
    for key, values in rows.items():
        total += key + values[0]

assert total == 168_550_400
