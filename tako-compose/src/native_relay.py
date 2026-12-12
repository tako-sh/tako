"""Run only in the runtime owner namespace, never as a host helper.

The namespace is shared by the service account's Netavark bridges. Only the
managed bridge may enter the relay. Its ports cannot forward to each other
or to other networks. Aardvark may forward DNS locally from the namespace.
"""
import asyncio
import ipaddress
import os
from pathlib import Path
import socket
import subprocess
import sys
import time


def isolation_rules(bridge, subnet, gateway):
    return f'''
add table bridge {bridge}
flush table bridge {bridge}
table bridge {bridge} {{
 chain forward {{ type filter hook forward priority -100; policy accept;
   meta ibrname "{bridge}" drop
 }}
}}
add table inet {bridge}
flush table inet {bridge}
table inet {bridge} {{
 chain input {{ type filter hook input priority -100; policy accept;
   iifname "lo" ip daddr {gateway} udp dport 53 accept
   iifname "lo" ip daddr {gateway} tcp dport 53 accept
   # Aardvark reaches this local gateway via lo. Its ephemeral reply
   # socket has the gateway address too, so accept the reverse direction.
   iifname "lo" ip saddr {gateway} ip daddr {gateway} udp sport 53 accept
   iifname "lo" ip saddr {gateway} ip daddr {gateway} tcp sport 53 accept
   iifname "{bridge}" ip saddr {subnet} ip daddr {gateway} tcp dport {{ 53, 80 }} accept
   iifname "{bridge}" ip saddr {subnet} ip daddr {gateway} udp dport 53 accept
   ip daddr {gateway} drop
   iifname "{bridge}" drop
 }}
 chain forward {{ type filter hook forward priority -100; policy accept;
   iifname "{bridge}" drop
   oifname "{bridge}" drop
 }}
}}
'''


def listener(gateway, port, kind=socket.SOCK_STREAM):
    sock = socket.socket(socket.AF_INET, kind)
    sock.setblocking(False)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    # The bridge gets its address when Netavark attaches the first service.
    sock.setsockopt(socket.IPPROTO_IP, getattr(socket, 'IP_FREEBIND', 15), 1)
    sock.bind((gateway, port))
    return sock


async def copy(reader, writer):
    while data := await reader.read(65536):
        writer.write(data)
        await writer.drain()
    writer.write_eof()


class Relay:
    def __init__(self, directory):
        self.directory = Path(directory)
        self.jobs = set()

    def start(self, work, *args):
        if len(self.jobs) >= 256:
            return False
        task = asyncio.create_task(work(*args))
        self.jobs.add(task)
        task.add_done_callback(self.jobs.discard)
        return True

    async def resolve(self, packet, udp):
        reader, writer = await asyncio.open_unix_connection(self.directory / 'compose-dns.sock')
        try:
            writer.write(bytes([udp]) + len(packet).to_bytes(2, 'big') + packet)
            await writer.drain()
            length = int.from_bytes(await reader.readexactly(2), 'big')
            return await reader.readexactly(length)
        finally:
            writer.close()

    async def datagram(self, transport, packet, peer):
        try:
            response = await asyncio.wait_for(self.resolve(packet, True), 4)
            transport.sendto(response, peer)
        except (OSError, asyncio.IncompleteReadError, asyncio.TimeoutError):
            # Drop incomplete replies so the DNS client can retry the query.
            return

    async def tcp_dns(self, reader, writer):
        length = int.from_bytes(await reader.readexactly(2), 'big')
        if length <= 4096:
            response = await self.resolve(await reader.readexactly(length), False)
            writer.write(len(response).to_bytes(2, 'big') + response)
            await writer.drain()

    def accept(self, reader, writer):
        if not self.start(self.stream, reader, writer):
            writer.close()

    async def stream(self, reader, writer):
        try:
            if writer.get_extra_info('sockname')[1] == 53:
                await asyncio.wait_for(self.tcp_dns(reader, writer), 4)
            else:
                upstream, destination = await asyncio.open_unix_connection(self.directory / 'compose-http.sock')
                try:
                    await asyncio.gather(copy(reader, destination), copy(upstream, writer))
                finally:
                    destination.close()
        except (OSError, asyncio.IncompleteReadError, asyncio.TimeoutError):
            # End only this stream when either peer disconnects or times out.
            return
        finally:
            writer.close()


class DNS(asyncio.DatagramProtocol):
    def __init__(self, relay):
        self.relay = relay

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, data, addr):
        if len(data) <= 4096:
            self.relay.start(self.relay.datagram, self.transport, data, addr)


async def run(ready, bridge, subnet, gateway, directory, host_ns):
    if os.readlink('/proc/self/ns/net') == host_ns or os.geteuid() != 0:
        raise RuntimeError('expected rootless runtime network namespace')
    subprocess.run(['nft', '-f', '-'], input=isolation_rules(bridge, subnet, gateway),
                   text=True, check=True)
    relay = Relay(directory)
    loop = asyncio.get_running_loop()
    udp, _ = await loop.create_datagram_endpoint(lambda: DNS(relay),
                                                 sock=listener(gateway, 53, socket.SOCK_DGRAM))
    http = await asyncio.start_server(relay.accept, sock=listener(gateway, 80))
    dns = await asyncio.start_server(relay.accept, sock=listener(gateway, 53))
    async with http, dns:
        # Abstract sockets are scoped to this network namespace. No host
        # addresses or client supplied request headers establish provenance.
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as health:
            health.bind(ready)
            done = asyncio.Event()
            loop.add_reader(sys.stdin, done.set)
            await done.wait()
    udp.close()


if __name__ == '__main__':
    ident, bridge, subnet, gateway, mode, *rest = sys.argv[1:]
    if bridge != 'tks' + ident[:12] or len(bytes.fromhex(ident)) != 16:
        raise ValueError('invalid network identity')
    if ipaddress.ip_address(gateway) not in ipaddress.ip_network(subnet):
        raise ValueError('invalid gateway')
    ready = '\0tako-private-' + ident
    if mode == '--check':
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as probe:
            # Allow the primary server to finish namespace setup on cold boot.
            for attempt in range(81):
                try:
                    probe.connect(ready)
                    break
                except ConnectionRefusedError:
                    if attempt == 80:
                        raise
                    time.sleep(0.1)
    else:
        asyncio.run(run(ready, bridge, subnet, gateway, mode, *rest))
