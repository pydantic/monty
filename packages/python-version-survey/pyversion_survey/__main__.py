"""`python -m pyversion_survey run|report`: see README.md."""

from __future__ import annotations

import argparse
import asyncio
import json
import re
import statistics
from collections import Counter
from datetime import date
from pathlib import Path
from typing import Any

from pydantic import BaseModel
from pydantic_ai import Agent

from . import models, tests

ROOT = Path(__file__).parents[1]
RESULTS = ROOT / 'results'
README = ROOT / 'README.md'
CALL_TIMEOUT = 900
ATTEMPTS = 3


def results_path(model: str) -> Path:
    return RESULTS / f'{models.short_name(model)}.json'


def load(model: str) -> dict[str, Any]:
    path = results_path(model)
    return json.loads(path.read_text()) if path.exists() else {'model': model}


async def ask[T: BaseModel](model: str, prompt: str, output_type: type[T], sem: asyncio.Semaphore) -> T:
    agent = Agent(models.resolve(model), output_type=output_type, retries=3)
    async with sem:
        for attempt in range(ATTEMPTS):
            try:
                result = await asyncio.wait_for(agent.run(prompt), CALL_TIMEOUT)
                return result.output
            except Exception:
                if attempt == ATTEMPTS - 1:
                    raise
                await asyncio.sleep(10 * 2**attempt)
    raise AssertionError('unreachable')


async def run_survey(model: str, sem: asyncio.Semaphore) -> dict[str, Any]:
    return (await ask(model, tests.SURVEY_PROMPT, tests.Survey, sem)).model_dump()


async def run_snippets(model: str, sem: asyncio.Semaphore) -> dict[str, Any]:
    out = (await ask(model, tests.SNIPPETS_PROMPT, tests.Snippets, sem)).model_dump()
    checks = await asyncio.gather(*(asyncio.to_thread(tests.check_snippet, f, code) for f, code in out.items()))
    return {f: {'code': code, **check} for (f, code), check in zip(out.items(), checks)}


async def run_explain(model: str, sem: asyncio.Semaphore, saved: dict[str, Any]) -> dict[str, Any]:
    """Asks about each program with no saved answer (an error counts as an answer, until `--force`)."""

    async def one(case: str, version: str, code: str) -> dict[str, Any]:
        prompt = tests.EXPLAIN_PROMPT.format(version=version, code=code.rstrip())
        try:
            answer = await ask(model, prompt, tests.Explanation, sem)
        except Exception as e:
            return {'version': version, 'passed': False, 'error': f'{type(e).__name__}: {e}'[:1000]}
        return {**answer.model_dump(), **tests.check_explanation(case, answer.stdout)}

    todo = {c: vc for c, vc in tests.cases().items() if c not in saved}
    answers = await asyncio.gather(*(one(c, v, code) for c, (v, code) in todo.items()))
    merged = {c: a for c, a in saved.items() if c in tests.cases()} | dict(zip(todo, answers))
    return {c: merged[c] for c in tests.cases()}


RUNNERS = {'survey': run_survey, 'snippets': run_snippets}


async def run_model(model: str, which: list[str], force: bool, sem: asyncio.Semaphore) -> None:
    data = load(model)
    for test in which:
        saved = {} if force or 'error' in data.get(test, {'error': 1}) else data[test]
        if saved and (test != 'explain' or saved.keys() >= tests.cases().keys()):
            continue
        try:
            if test == 'explain':
                data[test] = await run_explain(model, sem, saved)
            else:
                data[test] = await RUNNERS[test](model, sem)
        except Exception as e:
            data[test] = {'error': f'{type(e).__name__}: {e}'[:2000]}
        data[f'{test}_date'] = date.today().isoformat()
        results_path(model).write_text(json.dumps(data, indent=2) + '\n')
        print(f'{models.short_name(model)}: {test}', 'error' if 'error' in data[test] else 'done', flush=True)


async def run(args: argparse.Namespace) -> None:
    RESULTS.mkdir(exist_ok=True)
    for case in tests.cases():  # fail before any model call if a case does not run on CPython
        tests.expected_output(case)
    sem = asyncio.Semaphore(args.concurrency)
    chosen = models.select(args.models.split(','))
    await asyncio.gather(*(run_model(m, args.tests.split(','), args.force, sem) for m in chosen))
    report()


# ---------------------------------------------------------------------------------------------------- report

GROUPS = (('≤3.13', ('3.12', '3.13')), ('3.14', ('3.14',)), ('3.15', ('3.15',)))


def score(test: dict[str, Any] | None, versions: tuple[str, ...]) -> tuple[int, int] | None:
    if not test or 'error' in test:
        return None
    items = [v for v in test.values() if v.get('version') in versions and 'error' not in v]
    return (sum(bool(v['passed']) for v in items), len(items)) if items else None


def fmt(s: tuple[int, int] | None) -> str:
    return '–' if s is None else f'{s[0]}/{s[1]}'


def confidence(survey: dict[str, Any], version: str) -> int | None:
    return next((v['confidence'] for v in survey.get('per_version', []) if v['version'] == version), None)


def pct(items: list[tuple[int, int] | None]) -> str:
    got = [s for s in items if s]
    if not got:
        return '–'
    return f'{100 * sum(a for a, _ in got) / sum(b for _, b in got):.0f}%'


def report() -> None:
    rows: list[str] = []
    totals: dict[str, list[tuple[int, int] | None]] = {}
    recs: Counter[str] = Counter()
    conf: dict[str, list[int]] = {'3.14': [], '3.15': []}
    case_passes: Counter[str] = Counter()
    case_counts: Counter[str] = Counter()
    feature_passes: Counter[str] = Counter()
    feature_counts: Counter[str] = Counter()
    errors: list[str] = []
    for tier, tier_models in models.SETS.items():
        for model in tier_models:
            data = load(model)
            survey = data.get('survey') or {}
            if 'error' in survey:
                errors.append(f'{models.short_name(model)} survey: {survey["error"][:200]}')
                survey = {}
            if rec := survey.get('target_recommendation'):
                recs[rec] += 1
            for v in conf:
                if (c := confidence(survey, v)) is not None:
                    conf[v].append(c)
            cells = [
                models.short_name(model),
                tier,
                survey.get('highest_fluent', '–'),
                str(confidence(survey, '3.14') or '–'),
                str(confidence(survey, '3.15') or '–'),
                survey.get('target_recommendation', '–'),
            ]
            for test in ('snippets', 'explain'):
                t = data.get(test)
                if t and 'error' in t:
                    errors.append(f'{models.short_name(model)} {test}: {t["error"][:200]}')
                for label, versions in GROUPS:
                    s = score(t, versions)
                    totals.setdefault(f'{test} {label}', []).append(s)
                    cells.append(fmt(s))
                if t and 'error' not in t:
                    failed = {name: v['error'] for name, v in t.items() if 'error' in v}
                    for name, v in t.items():
                        if name not in failed:
                            (case_counts if test == 'explain' else feature_counts)[name] += 1
                            (case_passes if test == 'explain' else feature_passes)[name] += bool(v['passed'])
                    if failed:
                        first = next(iter(failed.values()))
                        errors.append(
                            f'{models.short_name(model)} {test}: {len(failed)}/{len(t)} not scored, e.g. {first[:220]}'
                        )
            rows.append('| ' + ' | '.join(cells) + ' |')

    def mean(xs: list[int]) -> str:
        return f'{statistics.mean(xs):.1f}' if xs else '–'

    total_cells = [
        '**All**',
        '',
        '',
        mean(conf['3.14']),
        mean(conf['3.15']),
        ', '.join(f'{k}: {n}' for k, n in sorted(recs.items())),
    ]
    total_cells += [
        f'**{pct(totals.get(f"{t} {label}", []))}**' for t in ('snippets', 'explain') for label, _ in GROUPS
    ]
    head = (
        '| Model | Tier | Says fluent up to | 3.14 confidence | 3.15 confidence | Recommends '
        '| Snippets ≤3.13 | Snippets 3.14 | Snippets 3.15 | Explain ≤3.13 | Explain 3.14 | Explain 3.15 |\n'
        '|---|---|---|---|---|---|---|---|---|---|---|---|'
    )
    lines = [head, *rows, '| ' + ' | '.join(total_cells) + ' |', '']

    lines += [
        '### Explain: models that gave the exact output, by program',
        '',
        '| Program | Version | Right |',
        '|---|---|---|',
    ]
    for case, (version, _) in tests.cases().items():
        lines.append(
            f'| [`{case}`](pyversion_survey/cases/{case}.py) | {version} | {case_passes[case]}/{case_counts[case]} |'
        )
    lines += [
        '',
        '### Snippets: models whose snippet passed, by feature',
        '',
        '| Feature | Version | Passed |',
        '|---|---|---|',
    ]
    for feature, (version, _) in tests.FEATURES.items():
        lines.append(f'| `{feature}` | {version} | {feature_passes[feature]}/{feature_counts[feature]} |')
    if errors:
        lines += ['', '### Errors', '', *(f'- {e}' for e in errors)]

    text = README.read_text()
    start, end = '<!-- results:start -->', '<!-- results:end -->'
    body = f'{start}\n\nGenerated by `report` on {date.today().isoformat()}.\n\n' + '\n'.join(lines) + f'\n\n{end}'
    README.write_text(re.sub(f'{start}.*{end}', lambda _: body, text, flags=re.DOTALL))
    print(f'wrote results to {README}')


def main() -> None:
    parser = argparse.ArgumentParser(prog='pyversion_survey')
    sub = parser.add_subparsers(dest='command', required=True)
    r = sub.add_parser('run', help='ask the models, check their answers, then write the report')
    r.add_argument('--models', default='tier1,tier2', help='set names, model strings or substrings, comma-separated')
    r.add_argument('--tests', default=','.join(tests.TESTS), help='survey, snippets and/or explain')
    r.add_argument('--force', action='store_true', help='ask again even where a result is saved')
    r.add_argument('--concurrency', type=int, default=16)
    sub.add_parser('report', help='rewrite the results section of README.md from results/')
    args = parser.parse_args()
    if args.command == 'run':
        asyncio.run(run(args))
    else:
        report()


if __name__ == '__main__':
    main()
