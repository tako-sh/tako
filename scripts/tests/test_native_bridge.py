"""Exercise the namespace relay over real local TCP/UDP and Unix sockets."""
import asyncio
import importlib.util
import os
from pathlib import Path
import socket
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('relay', ROOT / 'tako-compose/src/native_relay.py')
relay = importlib.util.module_from_spec(spec)
spec.loader.exec_module(relay)


class NativeBridgeTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        self.relay = relay.Relay(self.directory)

    @unittest.skipUnless(Path('/proc/self/ns/net').exists(), 'Linux namespaces required')
    async def test_never_installs_rules_in_the_host_namespace(self):
        with patch.object(relay.subprocess, 'run') as install:
            with self.assertRaises(RuntimeError):
                await relay.run('test', 'tks0123456789ab', '10.70.80.0/24', '10.70.80.1',
                                self.directory, os.readlink('/proc/self/ns/net'))
            install.assert_not_called()

    def test_isolate_ports_and_allow_only_dns_and_http_to_the_relay(self):
        bridge = 'tks0123456789ab'
        rules = relay.isolation_rules(bridge, '10.70.80.0/24', '10.70.80.1')
        self.assertIn(f'meta ibrname "{bridge}" drop', rules)
        self.assertIn(f'oifname "{bridge}" drop', rules)
        self.assertIn('ip daddr 10.70.80.1 drop', rules)
        grants = [line.strip() for line in rules.splitlines() if line.endswith(' accept')]
        # Aardvark's source and destination are both the gateway. Its DNS
        # replies must never open an ephemeral destination on the bridge.
        local = 'iifname "lo"'
        peer = f'iifname "{bridge}" ip saddr 10.70.80.0/24'
        self.assertCountEqual(grants, [
            f'{local} ip daddr 10.70.80.1 udp dport 53 accept',
            f'{local} ip daddr 10.70.80.1 tcp dport 53 accept',
            f'{local} ip saddr 10.70.80.1 ip daddr 10.70.80.1 udp sport 53 accept',
            f'{local} ip saddr 10.70.80.1 ip daddr 10.70.80.1 tcp sport 53 accept',
            f'{peer} ip daddr 10.70.80.1 tcp dport {{ 53, 80 }} accept',
            f'{peer} ip daddr 10.70.80.1 udp dport 53 accept',
        ])

    async def test_http_preserves_bytes_across_the_private_socket(self):
        async def echo(reader, writer):
            writer.write(await reader.read())
            await writer.drain()
            writer.close()

        upstream = await asyncio.start_unix_server(echo, self.directory / 'compose-http.sock')
        public = await asyncio.start_server(self.relay.accept, '127.0.0.1', 0)
        async with upstream, public:
            reader, writer = await asyncio.open_connection(*public.sockets[0].getsockname())
            request = b'GET / HTTP/1.1\r\nHost: api.prod.tako\r\n\r\n'
            writer.write(request)
            writer.write_eof()
            self.assertEqual(await asyncio.wait_for(reader.read(), 2), request)
            writer.close()
            await writer.wait_closed()

    async def test_udp_and_tcp_dns_relay_separate_transport_and_frame_length(self):
        queries = []

        async def answer(reader, writer):
            transport = await reader.readexactly(1)
            length = int.from_bytes(await reader.readexactly(2), 'big')
            queries.append((transport, await reader.readexactly(length)))
            writer.write(b'\x00\x05reply')
            await writer.drain()
            writer.close()

        upstream = await asyncio.start_unix_server(answer, self.directory / 'compose-dns.sock')
        async def receive(reader, writer):
            await self.relay.tcp_dns(reader, writer)
            writer.close()
        tcp = await asyncio.start_server(receive, '127.0.0.1', 0)
        loop = asyncio.get_running_loop()
        udp, _ = await loop.create_datagram_endpoint(lambda: relay.DNS(self.relay),
                                                      local_addr=('127.0.0.1', 0))
        self.addCleanup(udp.close)
        async with upstream, tcp:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
                client.setblocking(False)
                client.connect(udp.get_extra_info('sockname'))
                client.send(b'x' * 4097)
                client.send(b'query')
                self.assertEqual(await asyncio.wait_for(loop.sock_recv(client, 512), 2), b'reply')
            reader, writer = await asyncio.open_connection(*tcp.sockets[0].getsockname())
            writer.write(b'\x00\x05query')
            self.assertEqual(await asyncio.wait_for(reader.readexactly(7), 2), b'\x00\x05reply')
            writer.close()
            await writer.wait_closed()
            self.assertEqual(queries, [(b'\x01', b'query'), (b'\x00', b'query')])
