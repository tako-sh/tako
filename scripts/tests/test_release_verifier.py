import importlib.util
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('release_verifier', ROOT / 'scripts/release-verifier.py')
verifier = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verifier)


class ServerReleaseVerifierTests(unittest.TestCase):
    @unittest.skipUnless(shutil.which('openssl'), 'OpenSSL unavailable')
    def test_both_signatures_and_exact_artifact_are_required(self):
        fixture = ROOT / 'release/test-fixtures'
        installer = (ROOT / 'scripts/install-tako-server.sh').read_text()
        script = installer[installer.index('verify_release_checksum() ('):installer.index('sha_url=')]
        for name in ('rsa.pem', 'ml-dsa-65.pem'):
            production_key = (ROOT / 'release' / name).read_text()
            self.assertIn(production_key, script)
            script = script.replace(production_key, (fixture / name).read_text())
        with tempfile.TemporaryDirectory() as tmp:
            def verify(name='fixture.tar.gz'):
                return subprocess.run(['sh', '-eu', '-c', script + '\n' +
                    'tmp_extract=.\nverify_release_checksum checksum checksum.sig checksum.ml-dsa-65.sig "$1"',
                    'verify', name], cwd=tmp, capture_output=True, text=True)
            for item in fixture.glob('checksum*'):
                shutil.copy(item, tmp)
            result = verify()
            if 'ML-DSA-65' not in subprocess.run(['openssl', 'list', '-signature-algorithms'],
                                                 capture_output=True, text=True).stdout.upper():
                self.assertNotEqual(result.returncode, 0)
                self.skipTest('This host lacks ML-DSA-65, verified fail-closed behavior')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), '1' * 64)
            self.assertNotEqual(verify('wrong.tar.gz').returncode, 0)
            for item in fixture.glob('checksum*'):
                original = item.read_bytes()
                path = Path(tmp) / item.name
                for data in (b'', bytes([original[0] ^ 1]) + original[1:]):
                    path.write_bytes(data)
                    self.assertNotEqual(verify().returncode, 0)
                path.write_bytes(original)


class ReleaseVerifierTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.library = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.library.cleanup)
        verifier.load_crypto(Path(cls.library.name))

    def test_independent_signatures_and_exact_artifact_are_required(self):
        fixture = ROOT / 'release/test-fixtures'
        read = lambda name: (fixture / name).read_bytes()
        manifest, rsa, pq = [read(name) for name in ('checksum', 'checksum.sig', 'checksum.ml-dsa-65.sig')]
        keys = {'rsa_pem': read('rsa.pem'), 'pq_pem': read('ml-dsa-65.pem')}
        self.assertEqual(verifier.verify(manifest, rsa, pq, 'fixture.tar.gz', **keys), '1' * 64)
        for m, r, p, name in [(manifest, rsa, b'', 'fixture.tar.gz'),
                               (manifest, b'', pq, 'fixture.tar.gz'),
                               (manifest, rsa, bytes([pq[0] ^ 1]) + pq[1:], 'fixture.tar.gz'),
                               (manifest + b'x', rsa, pq, 'fixture.tar.gz'),
                               (manifest, rsa, pq, 'different.tar.gz')]:
            with self.assertRaises(ValueError):
                verifier.verify(m, r, p, name, **keys)
        with self.assertRaises(ValueError):
            verifier.verify(manifest, rsa, pq, 'fixture.tar.gz')

    def test_roots_match_the_rust_verifier(self):
        self.assertEqual(verifier.RSA_PEM, (ROOT / 'release/rsa.pem').read_text())
        self.assertEqual(verifier.MLDSA_PEM, (ROOT / 'release/ml-dsa-65.pem').read_text())


if __name__ == '__main__':
    unittest.main()
