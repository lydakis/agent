"""Optional macOS integration test. See ../README.md for prerequisites."""
import asyncio
import json
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

import asyncssh

from tests import test_sonny_app


class OnlyFixtureKey(asyncssh.SSHServer):
    def __init__(self, public_key):
        self.public_key = public_key

    def public_key_auth_supported(self):
        return True

    def validate_public_key(self, username, key):
        return username == 'fixture' and key == self.public_key


class Loopback(test_sonny_app.AppTests):
    def test_native_ssh(self):
        lead = self.client.request('create', bot='atlas.lead', workspace=str(self.path))
        child = self.client.request('create', bot='atlas.check', workspace=str(self.path),
                                    created_by='atlas.lead', created_by_id=lead['result']['bot_id'])
        self.assertIn('result', child)
        with TemporaryDirectory() as home:
            asyncio.run(self.run_bridge(Path(home)))

    async def run_bridge(self, home):
        operations = []
        sessions = []

        async def exchange(process):
            sessions.append(process.command)
            if process.command != "exec '/fixture/bin/sonny' app" or process.term_type:
                process.exit(1)
                return
            child = await asyncio.create_subprocess_exec(
                self.sonny, 'app', cwd=self.path, env=self.env,
                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL)

            async def forward():
                async for line in child.stdout:
                    process.stdout.write(line)
                    process.stderr.write(b"fixture diagnostic\n")

            pump = asyncio.create_task(forward())
            try:
                async for line in process.stdin:
                    request = json.loads(line)['request']
                    operations.append(request['op'])
                    if request['op'] == 'commons':
                        process.exit(1)
                        return
                    child.stdin.write(line)
                    await child.stdin.drain()
                    if request['op'] == 'tasks':
                        # Another client changes the store while the app is open.
                        self.client.request('create', bot='other.lead', workspace=str(self.path))
            finally:
                child.stdin.close()
                await child.wait()
                await asyncio.gather(pump, return_exceptions=True)

        identity = asyncssh.generate_private_key('ssh-ed25519')
        host = asyncssh.generate_private_key('ssh-ed25519')
        key = home / 'identity'
        key.touch(mode=0o600)
        identity.write_private_key(key)
        trust = home / 'trust'
        config = home / 'config'
        async with asyncssh.listen(
            '127.0.0.1', 0, server_host_keys=[host], encoding=None,
            server_factory=lambda: OnlyFixtureKey(identity.convert_to_public()),
            process_factory=exchange, allow_pty=False, agent_forwarding=False,
        ) as server:
            port = server.get_port()
            self.assertGreater(port, 1023)
            trust.write_bytes(f'[127.0.0.1]:{port} '.encode() + host.export_public_key())
            config.write_text(f"""Host 127.0.0.1
  Port {port}
  User fixture
  IdentityFile "{key}"
  IdentitiesOnly yes
  IdentityAgent none
  ForwardAgent no
  ClearAllForwardings yes
  UserKnownHostsFile "{trust}"
  GlobalKnownHostsFile none
  StrictHostKeyChecking yes
  UpdateHostKeys no
""")
            await asyncio.to_thread(
                subprocess.run, ['swift', 'test', '--package-path', 'sonny/mac',
                                 '--filter', 'nativeSSHLoopback'],
                env=dict(self.env, HOME=str(home), SONNY_TEST_LOOPBACK_CONFIG=str(config)),
                check=True, timeout=120)
        self.assertEqual(len(sessions), 2)
        self.assertEqual(operations, ['leads', 'tasks', 'send', 'wait', 'read', 'read', 'commons', 'leads'])


if __name__ == '__main__':
    unittest.main(defaultTest='Loopback.test_native_ssh')
