"""A slow store, as a client of the daemon's socket sees one.

A proxy on a socket of its own, in front of the daemon's: every reply
waits `delay_s` before it reaches the client, as one would behind a store
whose reads and writes take that long. A lease renewal is not held, since
the daemon answers it as its session reads it (#436) without the store,
and neither is a pushed event. Set `delay_s` to 0 to make the store fast
again; `renewals` counts the renewals that went through.
"""
import asyncio
import json
import threading
from concurrent.futures import Future
from pathlib import Path

# A page of history or approvals runs to megabytes on one line.
LINE = 64 * 1024 * 1024


class SlowSocket:
    def __init__(self, daemon, path, delay_s):
        self.daemon, self.path = str(daemon), Path(path)
        self.delay_s = delay_s
        self.renewals = 0
        started = Future()
        self.thread = threading.Thread(target=asyncio.run, args=(self.serve(started),), daemon=True)
        self.thread.start()
        started.result(timeout=10)

    async def serve(self, started):
        self.loop = asyncio.get_running_loop()
        self.stopped = asyncio.Event()
        try:
            server = await asyncio.start_unix_server(self.session, str(self.path), limit=LINE)
        except Exception as error:
            started.set_exception(error)
            return
        started.set_result(None)
        try:
            await self.stopped.wait()
        finally:
            # asyncio.run cancels and awaits the remaining sessions in this loop.
            server.close()

    async def session(self, reader, writer):
        writers = [writer]
        try:
            up_reader, up_writer = await asyncio.open_unix_connection(self.daemon, limit=LINE)
            writers.append(up_writer)
            await self.relay(reader, writer, up_reader, up_writer)
        except OSError:
            pass
        finally:
            for stream in writers:
                if self.stopped.is_set():
                    stream.transport.abort()
                else:
                    stream.close()
            try:
                await asyncio.gather(*(stream.wait_closed() for stream in writers), return_exceptions=True)
            except asyncio.CancelledError:
                # A graceful close may still be draining when the proxy stops.
                for stream in writers:
                    stream.transport.abort()
                raise

    async def relay(self, reader, writer, up_reader, up_writer):
        ops = {}

        def deliver(line):
            # The client may have gone while its reply was held.
            if not writer.is_closing():
                try:
                    writer.write(line)
                except (ConnectionError, OSError):
                    pass

        async def upward():
            try:
                await forward_requests()
            except (ConnectionError, OSError):
                pass
            up_writer.close()

        async def forward_requests():
            while line := await reader.readline():
                try:
                    request = json.loads(line)
                except ValueError:
                    request = {}
                if isinstance(request, dict) and 'id' in request:
                    ops[json.dumps(request['id'])] = request.get('op')
                    if request.get('op') == 'renew_approvals':
                        self.renewals += 1
                up_writer.write(line)
                await up_writer.drain()

        async def downward():
            try:
                await forward_replies()
            except (ConnectionError, OSError):
                pass
            writer.close()

        async def forward_replies():
            while line := await up_reader.readline():
                try:
                    message = json.loads(line)
                except ValueError:
                    message = {}
                op = ops.pop(json.dumps(message['id']), None) if 'id' in message else None
                if op is not None and op != 'renew_approvals' and self.delay_s:
                    self.loop.call_later(self.delay_s, deliver, line)
                else:
                    writer.write(line)
                    await writer.drain()

        async with asyncio.TaskGroup() as group:
            group.create_task(upward())
            group.create_task(downward())

    def close(self):
        try:
            self.loop.call_soon_threadsafe(self.stopped.set)
        except RuntimeError:
            if not self.loop.is_closed():
                raise
        self.thread.join()
