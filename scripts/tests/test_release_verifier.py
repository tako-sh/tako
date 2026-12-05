import importlib.util
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('release_verifier', ROOT / 'scripts/release-verifier.py')
verifier = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verifier)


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
