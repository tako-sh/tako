#!/usr/bin/env python3
"""Exercise the installed root helper and host WireGuard policy in a disposable container."""

import base64
import json
import shutil
import socket
import threading
import os
import subprocess
import time
from pathlib import Path


assert os.geteuid() == 0 and Path('/.dockerenv').is_file(), 'disposable root container required'
os.umask(0o077)


def run(*args, input=None):
    result = subprocess.run(args, input=input, text=True, capture_output=True, timeout=40)
    # Captured output can contain generated keys; never include it in an assertion.
    assert result.returncode == 0, f'{args[0]} failed'
    return result.stdout.strip()


# The root helper must not need a privileged engine or engine socket.
assert not shutil.which('docker') and not Path('/var/run/docker.sock').exists()
assert not shutil.which('podman')
run('env', '-i', 'PATH=/usr/sbin:/usr/bin:/sbin:/bin', 'crun', '--version')

ident = 'ab' * 16
dev = 'tako' + ident[:10]
helper = '/usr/local/libexec/tako/tako-network-helper'
config_dir = Path('/etc/wireguard/tako')
assert config_dir.stat().st_uid == 0 and config_dir.stat().st_mode & 0o777 == 0o700
network = Path('/opt/tako/networks') / ident
network.mkdir(mode=0o700)
private_key = run('wg', 'genkey')
public_key = run('wg', 'pubkey', input=private_key + '\n')
(network / 'desired.json').write_text(json.dumps({
    'network_id': ident, 'device_id': '12' * 32,
    'address': 'fd12:7461:6b6f::1/128', 'private_key': private_key, 'peers': [],
}))
deadline = time.monotonic() + 30
while not Path('/run/systemd/private').is_socket():
    assert time.monotonic() < deadline, 'systemd did not become ready'
    time.sleep(0.1)
run('systemctl', 'start', 'tako-network-helper.socket')
try:
    for action in ('apply', 'apply', 'isolate'):
        payload = (network / 'desired.json').read_text() if action == 'apply' else None
        assert json.loads(run(helper, ident, action, input=payload))['ok'], 'native helper rejected operation'
        assert run('wg', 'show', dev, 'public-key') == public_key, 'WireGuard key was not applied'
        assert run('wg', 'show', dev, 'listen-port') == '51820', 'WireGuard port was not applied'
        interfaces = json.loads(run('ip', '-j', '-6', 'address', 'show', 'dev', dev))
        assert any(a['local'] == 'fd12:7461:6b6f::1' and a['prefixlen'] == 128
                   for interface in interfaces for a in interface['addr_info']), 'IPv6 address missing'
        assert not list(config_dir.iterdir()), 'temporary WireGuard configuration was not removed'
    # A real peer in a separate namespace, with its UDP socket born in this
    # namespace. Exercise the installed helper and kernel, not a policy model.
    peer_private = run('wg', 'genkey')
    peer_public = run('wg', 'pubkey', input=peer_private + '\n')
    run('ip', 'netns', 'add', 'pq-peer')
    run('ip', 'link', 'add', 'pq-peer', 'type', 'wireguard')
    run('wg', 'setconf', 'pq-peer', '/dev/stdin', input=f'[Interface]\nPrivateKey = {peer_private}\nListenPort = 51821\n')
    run('ip', 'link', 'set', 'pq-peer', 'netns', 'pq-peer')
    run('ip', '-n', 'pq-peer', 'link', 'set', 'lo', 'up')
    run('ip', '-n', 'pq-peer', '-6', 'addr', 'add', 'fd12:7461:6b6f::2/128', 'dev', 'pq-peer')
    run('ip', '-n', 'pq-peer', 'link', 'set', 'pq-peer', 'up')
    run('ip', '-n', 'pq-peer', '-6', 'route', 'add', 'fd12:7461:6b6f::1/128', 'dev', 'pq-peer')
    config = json.loads((network / 'desired.json').read_text())
    psk = base64.b64encode(bytes([91]) * 32).decode()
    peer = {'device_id': '34' * 32, 'name': 'peer', 'public_key': peer_public,
            'address': 'fd12:7461:6b6f::2/128', 'kind': 'laptop',
            'preshared_key': psk, 'key_generation': '56' * 16,
            'key_expires_at': int(time.time()) + 60}
    config['peers'] = [peer]
    assert json.loads(run(helper, ident, 'apply', input=json.dumps(config)))['ok']

    def set_peer(key):
        run('ip', 'netns', 'exec', 'pq-peer', 'wg', 'set', 'pq-peer', 'peer', public_key, 'remove')
        keyed = f'PresharedKey = {key}\n' if key else ''
        run('ip', 'netns', 'exec', 'pq-peer', 'wg', 'setconf', 'pq-peer', '/dev/stdin',
            input=f'[Interface]\nPrivateKey = {peer_private}\n[Peer]\nPublicKey = {public_key}\n{keyed}AllowedIPs = fd12:7461:6b6f::1/128\nEndpoint = 127.0.0.1:51820\n')

    done = threading.Event()
    echo = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    echo.bind(('fd12:7461:6b6f::1', 53))
    echo.settimeout(0.2)
    def echo_packets():
        while not done.is_set():
            try:
                data, sender = echo.recvfrom(1024)
                echo.sendto(data, sender)
            except socket.timeout:
                # Wake periodically so stopping the fixture can join the thread.
                pass
    worker = threading.Thread(target=echo_packets)
    worker.start()
    def reaches():
        code = "import socket,os; s=socket.socket(socket.AF_INET6,socket.SOCK_DGRAM); s.settimeout(1); p=os.urandom(32); s.sendto(p,('fd12:7461:6b6f::1',53)); assert s.recv(1024)==p"
        return subprocess.run(['ip', 'netns', 'exec', 'pq-peer', 'python3', '-c', code],
            capture_output=True, timeout=3).returncode == 0
    try:
        set_peer(None)
        assert not reaches(), 'classical-only peer passed the keyed transport'
        set_peer(psk)
        assert reaches(), 'keyed peer could not exchange encrypted data'
        # A restarted responder can recover a new key for the same request
        # generation, even when its wall-clock expiry happens to be unchanged.
        peer['preshared_key'] = base64.b64encode(bytes([92]) * 32).decode()
        assert json.loads(run(helper, ident, 'apply', input=json.dumps(config)))['ok']
        assert not reaches(), 'recovered key preserved the old WireGuard session'
        set_peer(peer['preshared_key'])
        assert reaches(), 'recovered peer could not exchange encrypted data'
        peer['preshared_key'] = base64.b64encode(bytes([93]) * 32).decode()
        peer['key_generation'] = '78' * 16
        peer['key_expires_at'] = int(time.time()) + 8
        assert json.loads(run(helper, ident, 'apply', input=json.dumps(config)))['ok']
        assert not reaches(), 'rotation preserved the old WireGuard session'
        set_peer(peer['preshared_key'])
        assert reaches(), 'rotated peer could not exchange encrypted data'
        run('systemctl', 'stop', 'tako-network-helper.socket', 'tako-network-helper.service')
        while time.time() <= peer['key_expires_at'] + 0.2:
            time.sleep(0.1)
        assert peer_public in run('wg', 'show', dev, 'peers'), 'fixture lost its peer unexpectedly'
        assert not reaches(), 'expired lease still passed data after the helper stopped'
    finally:
        done.set()
        worker.join(timeout=1)
        echo.close()
        run('ip', 'netns', 'delete', 'pq-peer')
        run('systemctl', 'start', 'tako-network-helper.socket')
    assert json.loads(run(helper, ident, 'remove'))['ok'], 'native helper removal failed'
    assert dev not in run('wg', 'show', 'interfaces').split(), 'WireGuard interface was not removed'
finally:
    (network / 'desired.json').unlink()
    network.rmdir()

print('PASS: installed helper exchanges keyed data, rejects classical peers, rotates sessions and enforces expiry after stopping')
