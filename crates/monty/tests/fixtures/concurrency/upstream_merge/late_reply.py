# ruff: noqa: F821
import asyncio
import json

events = []


async def child(name):
    try:
        request = exchange(name)
        events.append(await request)
    finally:
        if name == 'A':
            cleanup = exchange('release')
            events.append(await cleanup)
            await exchange('audit:' + json.dumps(events))


async def main():
    async with asyncio.TaskGroup() as group:
        group.create_task(child('A'))
        group.create_task(child('B'))
    return json.dumps('unexpected completion')


asyncio.run(main())
