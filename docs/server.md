# Agent Sandboxes

[Agent Sandboxes](https://pydantic.dev/logfire/agent-sandboxes) is Monty hosted in [Pydantic Logfire](https://pydantic.dev/logfire).
Pydantic runs the workers in Logfire Cloud, and every session and run is traced in your Logfire project beside the
agent that started it.
It is in beta, in Logfire's US and EU regions.

The [Agent Sandboxes documentation](https://pydantic.dev/docs/logfire/agent-sandboxes/) covers setup, limits, sessions
and the web UI in full; this page summarises how it relates to OSS Monty.

## OSS Monty or Agent Sandboxes

Both run the same interpreter, so sandboxed code supports the same Python subset (see [Limitations](limitations/index.md)).
The difference is who runs the workers.

|                 | OSS Monty                                                   | Agent Sandboxes                                                                                                                                             |
| --------------- | ----------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Workers         | a pool of worker processes on your machines                 | a dedicated sandbox in Logfire Cloud for each checkout, over one HTTP/2 connection                                                                          |
| Resource limits | set by you (see [Resource Limits](resource-limits.md))      | fixed: 50 ms processing time per run, 20 MiB memory per session, 1,000 host function calls per session                                                      |
| Saved sessions  | `dump()` returns the session's bytes, which you store       | Logfire stores the session for 7 days, and `dump()` returns its ID                                                                                          |
| Tracing         | you instrument it, for example `logfire.instrument_monty()` | each session and run is a span in your Logfire project, joined to the calling trace                                                                         |
| Cost            | free, MIT licensed                                          | billed per invocation (one `feed_run()` or `feed_start()`), with free invocations on every Logfire plan; see [pricing](https://pydantic.dev/pricing#addons) |

Sandboxed code runs in Logfire Cloud, not in your application's processes.
Host functions still run in your application, with their own access.

## Getting started

1. Enable Agent Sandboxes on a Logfire project, from the organization's early access settings or by choosing
    "Use Agent Sandboxes" when creating a project.
1. Create an execution key under **AI Runtime > Agent Sandboxes > Setup** and set it as `LOGFIRE_API_KEY`.
    The key also selects the data region.
1. Install the client: `uv add 'logfire[agent-sandboxes]'`, which installs `pydantic-monty-client`.

`logfire.agent_sandboxes()` returns an [`AsyncMontyRemote`][pydantic_monty.AsyncMontyRemote] pool, so sessions have
the same API as a local pool:

```python test="skip"
import asyncio

import logfire


async def get_weather(city: str) -> str:
    return f'sunny in {city}'


async def main() -> None:
    async with logfire.agent_sandboxes() as pool:
        async with pool.checkout() as session:
            result = await session.feed_run(
                "get_weather('Tokyo')",
                external_lookup={'get_weather': get_weather},
            )
            print(result)


asyncio.run(main())
```

From TypeScript, use `agentSandboxes()` from `@pydantic/logfire-agent-sandboxes` with `@pydantic/monty`; see the
[TypeScript guide](https://pydantic.dev/docs/logfire/agent-sandboxes/typescript/).
In Pydantic AI, `CodeMode(monty_sandbox=logfire.agent_sandboxes)` runs code mode in Agent Sandboxes
(`pydantic-ai-harness` 0.67.0 or later).

## Data sent to Logfire

Sandboxed code, its inputs, host function arguments and results, and printed output are sent to Logfire to run and
are recorded in your project.
Client-side scrubbing does not redact them, and an ephemeral session (`checkout(ephemeral=True)`) is still traced.

## Self-hosting

Agent Sandboxes cannot be self-hosted yet.
It is planned as part of Logfire's self-hosted Enterprise deployment.
If you need to run it on your own hardware, [contact us](https://pydantic.dev/contact).
