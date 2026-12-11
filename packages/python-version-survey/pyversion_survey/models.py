"""The models asked, and how to reach them through the Pydantic AI Gateway.

The model sets are copied from the model registry's benchmarks (`benchmarks/model_sets.py` in
pydantic/model-registry, 2 December 2026): `tier1` is the 20 leading and most-used models, `tier2` the next 12.
OpenRouter models are pinned to one host each, as there, so answers come from a known deployment.

Every call goes through the Gateway, authenticated with `LOGFIRE_API_KEY`.
"""

from __future__ import annotations

import os

from pydantic_ai.models import Model

TIER1 = (
    'gateway/anthropic:claude-fable-5-2',
    'gateway/anthropic:claude-opus-5-5',
    'gateway/anthropic:claude-sonnet-5-5',
    'gateway/anthropic:claude-haiku-5-5',
    'gateway/openai:gpt-6.2-astra',
    'gateway/openai:gpt-6.2-sol',
    'gateway/openai:gpt-6.1-sol',
    'gateway/openai:gpt-6.1-terra',
    'gateway/openai:gpt-6-luna',
    'gateway/google-cloud:gemini-4-carbon',
    'gateway/google-cloud:gemini-4-neon',
    'gateway/google-cloud:gemini-4-argon',
    'gateway/google-cloud:gemini-4-hydrogen',
    'gateway/google-cloud:gemini-3.8-flash',
    'gateway/doubleword:moonshotai/Kimi-K3.1-Pro',
    'gateway/doubleword:zai-org/GLM-5.3',
    'gateway/doubleword:zai-org/GLM-5.3-Flash',
    'gateway/doubleword:deepseek-ai/DeepSeek-V4.1-Flash',
    'gateway/doubleword:deepseek-ai/DeepSeek-V4-Pro-0813',
    'gateway/doubleword:Qwen/Qwen3.8-27B-FP8',
)

TIER2 = (
    'gateway/openai:gpt-6-astra',
    'gateway/openai:gpt-6-sol',
    'gateway/anthropic:claude-opus-5',
    'gateway/anthropic:claude-sonnet-5',
    'gateway/anthropic:claude-fable-5-1',
    'gateway/openrouter:minimax/minimax-m3.1-flash',
    'gateway/openrouter:minimax/minimax-m3',
    'gateway/openrouter:nvidia/nemotron-3.5-super-vl',
    'gateway/doubleword:meta/muse-spark-open',
    'gateway/meta-muse:muse-wonder-1.0',
    'gateway/openrouter:x-ai/grok-4.7',
    'gateway/openrouter:x-ai/grok-4.6',
)

SETS = {'tier1': TIER1, 'tier2': TIER2}

OPENROUTER_HOSTS = {
    'x-ai/grok-4.7': 'xai',
    'x-ai/grok-4.6': 'xai',
    'minimax/minimax-m3': 'parasail/fp8',
    'minimax/minimax-m3.1-flash': 'parasail/fp8',
    'nvidia/nemotron-3.5-super-vl': 'baseten/fp4',
}
# Meta's Model API answers 400 to a forced tool choice; Muse Spark on Doubleword, forced, writes tool calls as text
NO_FORCED_TOOL_CHOICE = frozenset({'gateway/meta-muse:muse-wonder-1.0', 'gateway/doubleword:meta/muse-spark-open'})


def select(specs: list[str]) -> list[str]:
    """Set names (`tier1`, `tier2`), full model strings, or substrings of them."""
    every = TIER1 + TIER2
    chosen: list[str] = []
    for spec in specs:
        found = SETS.get(spec) or ((spec,) if spec in every else tuple(m for m in every if spec in m)) or (spec,)
        chosen.extend(m for m in found if m not in chosen)
    return chosen


def short_name(model: str) -> str:
    return model.split(':', 1)[1].split('/')[-1]


def _gateway(upstream: str, route: str | None = None):
    from pydantic_ai.providers.gateway import gateway_provider

    key = os.environ.get('LOGFIRE_API_KEY')
    if not key:
        raise RuntimeError('set LOGFIRE_API_KEY: every model is called through the Pydantic AI Gateway')
    return gateway_provider(upstream, route=route, api_key=key)


def resolve(model: str) -> Model:
    prefix, _, name = model.partition(':')
    route = prefix.removeprefix('gateway/')
    profile = None
    if model in NO_FORCED_TOOL_CHOICE:
        from pydantic_ai.profiles import ModelProfile

        profile = ModelProfile(supports_forced_tool_choice=False)
    if route in ('doubleword', 'meta-muse'):
        from pydantic_ai.models.openai import OpenAIChatModel

        return OpenAIChatModel(name, provider=_gateway('openai', route=route), profile=profile)
    if route == 'openrouter':
        from pydantic_ai.models.openrouter import OpenRouterModel, OpenRouterModelSettings

        settings = OpenRouterModelSettings(
            openrouter_provider={'only': [OPENROUTER_HOSTS[name]], 'allow_fallbacks': False}
        )
        return OpenRouterModel(name, provider=_gateway('openai', route='openrouter'), settings=settings)
    if route == 'openai':
        from pydantic_ai.models.openai import OpenAIResponsesModel

        return OpenAIResponsesModel(name, provider=_gateway('openai'))
    if route == 'anthropic':
        from pydantic_ai.models.anthropic import AnthropicModel

        return AnthropicModel(name, provider=_gateway('anthropic'))
    if route == 'google-cloud':
        from pydantic_ai.models.google import GoogleModel

        return GoogleModel(name, provider=_gateway('google-cloud'))
    raise ValueError(f'{model}: expected gateway/<route>:<model>')
