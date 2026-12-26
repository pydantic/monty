import heapq

h = [3, 1, 4, 1, 5]
heapq.heapify_max(h)
print(heapq.heappop_max(h), heapq.heappop_max(h), h[0])
try:
    print(list(map(pow, [1, 2, 3], [1, 2], strict=True)))
except ValueError as e:
    print(type(e).__name__)
