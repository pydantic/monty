# === globals() ===

GLOBAL_VAR = 42

# Module-level globals() sees bound module variables
g_mod = globals()
assert isinstance(g_mod, dict)
assert g_mod['GLOBAL_VAR'] == 42
assert repr(globals) == '<built-in function globals>'


# Inside a function, globals() returns module globals, NOT function locals
def check_in_func(local_param=99):
    local_only = 'secret'
    g = globals()
    assert g['GLOBAL_VAR'] == 42
    assert 'local_param' not in g
    assert 'local_only' not in g
    assert 'local_only' in locals()


check_in_func()


# Inside nested functions / closures, globals() still returns module globals
def outer():
    x = 1

    def inner():
        y = 2
        g = globals()
        assert g['GLOBAL_VAR'] == 42
        assert 'x' not in g
        assert 'y' not in g

    inner()


outer()

# Inside eval/exec with an explicit globals dict, globals() is that exact dict
ns = {'a': 10}
assert eval('globals()', ns) is ns

g_dict = {'gx': 100}
l_dict = {'lx': 200}
exec('seen_g = globals()\nseen_l = locals()\nglobals()["added"] = 300', g_dict, l_dict)
assert l_dict['seen_g'] is g_dict
assert l_dict['seen_l'] is l_dict
assert g_dict['added'] == 300

# Function defined inside exec(src, g_dict, l_dict) binds to g_dict
exec('def fn_in_exec(p=1):\n    return globals(), locals()', g_dict, l_dict)
ret_g, ret_l = l_dict['fn_in_exec']()
assert ret_g is g_dict
assert ret_l == {'p': 1}

# === Error cases ===
try:
    globals(1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'globals() takes no arguments (1 given)'

try:
    globals(1, 2)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'globals() takes no arguments (2 given)'

try:
    globals(x=1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'globals() takes no keyword arguments'
