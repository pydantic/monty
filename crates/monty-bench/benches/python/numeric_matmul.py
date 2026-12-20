# Multiplies two 40x40 float matrices stored as lists of lists.
# The inner loop reads `A[i][k]` and `B[k][j]`, so each item read goes through a list that is itself a list item.


def multiply(A, B, C):
    size = len(A)
    for i in range(size):
        for j in range(size):
            total = 0.0
            for k in range(size):
                total += A[i][k] * B[k][j]
            C[i][j] = total


SIZE = 40
A = [[(i + j) % 7 + 0.5 for j in range(SIZE)] for i in range(SIZE)]
B = [[(i * j) % 5 + 0.25 for j in range(SIZE)] for i in range(SIZE)]
C = [[0.0] * SIZE for _ in range(SIZE)]
for _ in range(5):
    multiply(A, B, C)
assert C[3][5] == 35.75
assert sum(sum(row) for row in C) == 415_160.0
