# Rejecting a closure before compilation must release all four arguments.
source = 'pass\n' * 10
global_ns = {}
local_ns = {}
closure = []
try:
    exec(source, global_ns, local_ns, closure=closure)
except TypeError:
    pass
else:
    raise AssertionError('expected exec to reject the closure')
# ref-counts={'source': 1, 'global_ns': 1, 'local_ns': 1, 'closure': 1}
