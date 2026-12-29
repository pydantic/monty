---
description: "Agent Sandboxes is Monty hosted in Pydantic Logfire: see how it differs from OSS Monty, how to get started and what data is sent to Logfire."
---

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

|                 | OSS Monty                                                    | Agent Sandboxes                                                                                                                                             |
| --------------- | ------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Workers         | a pool of worker processes on your machines                  | a dedicated sandbox in Logfire Cloud for each checkout, over one HTTP/2 connection                                                                          |
| Resource limits | set by you (see [Resource Limits](resource-limits.md))       | fixed: 50 ms processing time per run (not counting time waiting on host functions), 20 MiB memory per session, 1,000 host function calls per session        |
| Saved sessions  | `dump()` returns the session's bytes, which you store        | Logfire stores the session for 7 days, unless it is ephemeral, and `dump()` returns its ID                                                                  |
| Files           | host directories you mount, read and written on your machine | hosted volumes that Logfire stores, mounted through a profile                                                                                               |
| Tracing         | you instrument it, for example `logfire.instrument_monty()`  | each session and run is a span in your Logfire project, joined to the caller's current trace, if any                                                        |
| Cost            | free, MIT licensed                                           | billed per invocation (one `feed_run()` or `feed_start()`), with free invocations on every Logfire plan; see [pricing](https://pydantic.dev/pricing#addons) |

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

## Saved sessions and fan-out

With OSS Monty, `dump()` returns the whole serialized session, and you store it, keep it intact and pass all of it back
to `load_session()` (see [Snapshots](snapshots.md)).
With Agent Sandboxes, Logfire stores the state and `dump()` returns a short ID: keep that ID wherever you keep the
agent's conversation, and pass it to `load_session()` from any connection or process within 7 days.

Sessions are also saved without a `dump()` call: after 60 seconds idle, when your application disconnects, and during a
server redeploy, when the client resumes the session on another server and repeats the interrupted call.

Each `load_session()` starts a new, independent session, so loading one ID in several sessions fans the work out into
branches from the same starting point:

```python test="skip"
import asyncio

import logfire


async def main() -> None:
    async with logfire.agent_sandboxes() as pool:
        async with pool.checkout() as session:
            await session.feed_run('items = [1]')
            base = await session.dump()

        async def branch(value: str) -> str:
            async with pool.checkout() as fork:
                await fork.load_session(base)
                await fork.feed_run(f'items.append({value!r})')
                return await fork.feed_run('repr(items)')

        print(await asyncio.gather(branch('a'), branch('b')))


asyncio.run(main())
```

Run an expensive setup once, then start many tasks from it, or let an agent try several approaches and keep the best.
Changes in one branch are not visible in the others, and a branch can be dumped and forked again.
See [sessions](https://pydantic.dev/docs/logfire/agent-sandboxes/sessions/) for what is saved and when.

## Volumes

A volume is a set of files that Logfire stores and manages, separately from Python state, so sessions can keep files
between runs and share them.
Create a volume under **AI Runtime > Agent Sandboxes > Volumes**, then mount it on a profile at a path such as `/data`,
read-only or read-write.
Sessions checked out with that profile, by passing the UUID Logfire generated for it (**Copy profile ID** in the
profile's menu) as `pool.checkout(profile=...)`, see the files at that path:

```python test="skip"
import asyncio

import logfire

PROFILE_ID = '...'  # from Copy profile ID


async def main() -> None:
    async with logfire.agent_sandboxes() as pool:
        async with pool.checkout(profile=PROFILE_ID) as session:
            await session.feed_run(
                "from pathlib import Path\nPath('/data/report.txt').write_text('shared between sessions')"
            )


asyncio.run(main())
```

Restoring a snapshot does not roll volume files back: a snapshot saves Python state, and the files keep their current
contents.
Deleting a volume deletes its files.
See [volumes](https://pydantic.dev/docs/logfire/agent-sandboxes/volumes/) and
[profiles](https://pydantic.dev/docs/logfire/agent-sandboxes/profiles/).

## Data sent to Logfire

Sandboxed code, its inputs, host function arguments and results, and printed output are sent to Logfire to run and
are recorded in your project.
Saved session state is kept for up to 7 days, and volume files until you delete them.
Client-side scrubbing does not redact them, and an ephemeral session (`checkout(ephemeral=True)`) is still traced.

## Self-hosting and BYOC

If you want to run Agent Sandboxes on your own infrastructure, self-hosted or in your own cloud account (BYOC),
[get in touch](https://pydantic.dev/contact).
