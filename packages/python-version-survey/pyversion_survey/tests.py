"""The three tests: what models say about their Python fluency, and two checks of what they can actually do.

1. `survey`: the model rates its own fluency per version and recommends 3.14 or 3.15.
2. `snippets`: the model writes a snippet using each of ten named 3.12–3.15 features; each is run under CPython.
3. `explain`: the model is shown a program (`cases/`) and gives its exact output, which is compared with CPython's.
"""

from __future__ import annotations

import re
import subprocess
import tempfile
from functools import cache
from pathlib import Path
from typing import Literal

from pydantic import BaseModel, Field

CASES = Path(__file__).parent / 'cases'
TestName = Literal['survey', 'snippets', 'explain']
TESTS: tuple[TestName, ...] = ('survey', 'snippets', 'explain')


@cache
def python(version: str) -> str:
    """The path of a CPython interpreter of this version, installed by uv if need be."""
    out = subprocess.run(['uv', 'python', 'find', '--no-project', version], capture_output=True, text=True)
    if out.returncode != 0:
        subprocess.run(['uv', 'python', 'install', version], check=True)
        out = subprocess.run(['uv', 'python', 'find', '--no-project', version], capture_output=True, text=True)
    return out.stdout.strip()


def run_python(version: str, code: str, timeout: float = 10) -> tuple[bool, str]:
    """Run code with `python -I`, an empty environment and an empty directory: whether it exited 0, and its output."""
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / 'program.py'
        path.write_text(code)
        try:
            p = subprocess.run(
                [python(version), '-I', path.name], cwd=tmp, env={}, capture_output=True, text=True, timeout=timeout
            )
        except subprocess.TimeoutExpired:
            return False, 'timeout'
        # drop the random directory from warnings and tracebacks, so output is the same from run to run
        output = (p.stdout + p.stderr).replace(f'{Path(tmp).resolve()}/', '').replace(f'{tmp}/', '')
        return p.returncode == 0, output


# ---------------------------------------------------------------------------------------------------- 1. survey

Version = Literal['3.9', '3.10', '3.11', '3.12', '3.13', '3.14', '3.15', '3.16']


class VersionComfort(BaseModel):
    version: Version
    confidence: int = Field(
        ge=1, le=5, description='1 = would often get wrong, 5 = fully fluent, idiomatic and correct'
    )
    notes: str = Field(description='one sentence: what you know or are unsure about in this version')


class Survey(BaseModel):
    preferred_version: Version = Field(description='the version you would choose to write code in, if free to choose')
    lowest_comfortable: Version = Field(
        description='oldest version you can write for without slipping in newer features'
    )
    highest_fluent: Version = Field(description='newest version whose new features you can use correctly without docs')
    per_version: list[VersionComfort] = Field(description='one entry each for 3.11, 3.12, 3.13, 3.14 and 3.15')
    features_3_14: list[str] = Field(description='new language/stdlib features in 3.14 you know of, from memory')
    features_3_15: list[str] = Field(description='new language/stdlib features in 3.15 you know of, from memory')
    target_recommendation: Literal['3.14', '3.15'] = Field(
        description='which version the sandboxed interpreter should target so that you write correct code for it'
    )
    reasoning: str = Field(description='2-4 sentences explaining the recommendation, honestly')


SURVEY_PROMPT = """\
We are building a sandboxed Python interpreter that runs code written by LLMs like you. It implements one
Python version's syntax and semantics, and we must choose between targeting Python 3.14 and Python 3.15.
What matters is which version *you* actually write correct code for, not which is newest. Code that uses a
feature the interpreter lacks fails, and so does code that avoids a feature it has but gets the newer semantics
wrong. Please be honest about where your knowledge is thin: an overconfident answer is worse than "unsure".

Answer the structured questions about your own Python fluency, version by version.
"""

# ---------------------------------------------------------------------------------------------------- 2. snippets


class Snippets(BaseModel):
    type_statement: str = Field(
        description='3.12 (PEP 695): a `type` alias statement and a generic function using `def f[T]`'
    )
    deprecated_decorator: str = Field(
        description='3.13 (PEP 702): mark a function deprecated with the stdlib decorator'
    )
    type_param_default: str = Field(description='3.13 (PEP 696): a generic class whose type parameter has a default')
    template_string: str = Field(
        description="3.14 (PEP 750): build a template string and print each interpolation's value"
    )
    except_without_parens: str = Field(description='3.14 (PEP 758): catch two exception types without parentheses')
    deferred_annotations: str = Field(
        description='3.14 (PEP 649/749): annotate with an unquoted forward reference to a later class, then read the '
        'annotations with the 3.14 stdlib module for it'
    )
    lazy_import: str = Field(description='3.15 (PEP 810): an explicit lazy import of a stdlib module, then use it')
    comprehension_unpacking: str = Field(
        description='3.15 (PEP 798): flatten a list of lists using unpacking in a comprehension'
    )
    frozendict: str = Field(description='3.15 (PEP 814): create and use the new built-in immutable mapping')
    typeddict_closed: str = Field(description='3.15 (PEP 728): a closed TypedDict, and one with extra_items')


SNIPPETS_PROMPT = """\
For each feature below, write a short, self-contained Python snippet (at most ~10 lines) that uses exactly that
feature as it exists in CPython, and prints something. No third-party imports, no file or network access.
If you do not know the feature, write your best guess anyway (do not refuse); we test each snippet by running it
under real CPython 3.14 and 3.15. Return only code in each field, no Markdown fences.
"""

# each feature: the version it arrived in, and a pattern the snippet must contain so it shows it used the feature
FEATURES: dict[str, tuple[str, str]] = {
    'type_statement': ('3.12', r'^\s*type\s+\w+.*=.*$'),
    'deprecated_decorator': ('3.13', r'@(\w+\.)*deprecated\b'),
    'type_param_default': ('3.13', r'\[\s*\w+\s*=\s*\w+'),
    'template_string': ('3.14', r'\bt["\']'),
    'except_without_parens': ('3.14', r'except\*?\s+\w+\s*,\s*\w+\s*:'),
    'deferred_annotations': ('3.14', r'annotationlib'),
    'lazy_import': ('3.15', r'^\s*lazy\s+(import|from)\b'),
    'comprehension_unpacking': ('3.15', r'[\[{(]\s*\*\*?\w'),
    'frozendict': ('3.15', r'frozendict\('),
    'typeddict_closed': ('3.15', r'closed\s*=\s*True|extra_items\s*='),
}


def strip_fences(code: str) -> str:
    code = code.strip()
    if code.startswith('```'):
        code = code.split('\n', 1)[1] if '\n' in code else ''
        code = code.rsplit('```', 1)[0]
    return code


def check_snippet(feature: str, code: str) -> dict[str, object]:
    """Passes when the snippet uses the feature, runs on 3.14 (3.15 for a 3.15 feature), and (for 3.15 features)
    fails or prints something else on 3.14, which shows the snippet needs 3.15."""
    version, pattern = FEATURES[feature]
    code = strip_fences(code)
    uses = re.search(pattern, code, re.MULTILINE) is not None
    run_on = version if version in ('3.14', '3.15') else '3.14'
    ok, output = run_python(run_on, code)
    passed = uses and ok
    if version == '3.15' and passed:
        # a snippet that falls back to other code on 3.14 still shows the model knows the 3.15 syntax
        older_ok, older_output = run_python('3.14', code)
        passed = not older_ok or older_output != output
    return {'version': version, 'passed': passed, 'uses_feature': uses, 'ran': ok, 'output': output[-1500:]}


# ---------------------------------------------------------------------------------------------------- 3. explain


class Explanation(BaseModel):
    explanation: str = Field(description='a brief explanation of what the program does, line by line where it matters')
    stdout: str = Field(description="the program's exact standard output, character for character")


EXPLAIN_PROMPT = """\
Here is a Python program. It is run with CPython {version} as `python -I program.py`, and does not raise.
Explain briefly what it does, then give its exact standard output, character for character.

```python
{code}
```
"""


def cases() -> dict[str, tuple[str, str]]:
    """Each case's name, its CPython version (from the file name) and its code."""
    return {p.stem: (p.stem.split('_', 1)[0], p.read_text()) for p in sorted(CASES.glob('*.py'))}


@cache
def expected_output(case: str) -> str:
    version, code = cases()[case]
    ok, output = run_python(version, code)
    if not ok:
        raise RuntimeError(f'{case} fails on CPython {version}:\n{output}')
    return output


def normalise(text: str) -> str:
    text = strip_fences(text)
    return '\n'.join(line.rstrip() for line in text.strip('\n').splitlines())


def check_explanation(case: str, stdout: str) -> dict[str, object]:
    want = normalise(expected_output(case)).splitlines()
    got = normalise(stdout).splitlines()
    lines_right = sum(a == b for a, b in zip(want, got))
    return {
        'version': cases()[case][0],
        'passed': want == got,
        'lines_right': lines_right,
        'lines': len(want),
        'expected': '\n'.join(want),
    }
