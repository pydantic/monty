import annotationlib


def f(x: Undefined, y: int) -> list[Undefined]:
    pass


print(annotationlib.get_annotations(f, format=annotationlib.Format.STRING))
try:
    f.__annotations__
except NameError as e:
    print(type(e).__name__)
fr = annotationlib.get_annotations(f, format=annotationlib.Format.FORWARDREF)
print(type(fr['x']).__name__, fr['y'])
