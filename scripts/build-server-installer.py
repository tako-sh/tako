#!/usr/bin/env python3
"""Assemble the standalone server installer from ordered source fragments."""
import argparse
from pathlib import Path

ROOT = Path(__file__).resolve().parent
PARTS = (
    "00-bootstrap.sh",
    "10-management.sh",
    "15-pairing.sh",
    "20-upgrade.sh",
    "30-access.sh",
    "40-network.sh",
    "50-dependencies.sh",
    "60-install.sh",
    "70-config.sh",
    "75-runtime.sh",
    "80-services.sh",
)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail if the shipped installer is stale")
    args = parser.parse_args()
    verifier = (ROOT / "release-verifier.py").read_bytes().rstrip()
    generated = b"".join((ROOT / "server-installer" / name).read_bytes() for name in PARTS)
    generated = generated.replace(b"@TAKO_RELEASE_VERIFIER@", verifier)
    cli = ROOT / "install-tako.sh"
    current = cli.read_bytes()
    start = current.index(b"\n", current.index(b"<<'TAKO_RELEASE_VERIFIER_PY'")) + 1
    end = current.index(b"\nTAKO_RELEASE_VERIFIER_PY", start)
    updated = current[:start] + verifier + current[end:]
    if args.check and updated != current:
        parser.exit(1, "CLI release verifier is stale; run python3 scripts/build-server-installer.py\n")
    if not args.check:
        cli.write_bytes(updated)
    destination = ROOT / "install-tako-server.sh"
    if args.check:
        if destination.read_bytes() != generated:
            parser.exit(1, "Server installer is stale; run python3 scripts/build-server-installer.py\n")
    else:
        destination.write_bytes(generated)


if __name__ == "__main__":
    main()
