import { describe, expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { join } from "node:path";
import {
  bytes,
  copyFile,
  expectFail,
  expectOk,
  readFile,
  removeTemp,
  ROOT,
  run,
  SCRIPTS,
  tempDir,
  writeBytes,
  writeExecutable,
  writeFile,
} from "./helpers.ts";

const openssl = run("openssl", ["list", "-signature-algorithms"]);
const hasMlDsa = openssl.status === 0 && openssl.stdout.toUpperCase().includes("ML-DSA-65");

function verifierScript(source: string, endMarker: string): string {
  const start = source.indexOf("verify_release_checksum() (");
  const end = source.indexOf(endMarker, start);
  if (start < 0 || end < 0) throw new Error("release verifier not found");
  return source.slice(start, end);
}

describe("ServerReleaseVerifierTests", () => {
  test("reports OpenSSL without ML-DSA-65 support before verifying signatures", () => {
    const tmp = tempDir();
    try {
      writeExecutable(
        join(tmp, "openssl"),
        "#!/bin/sh\nif [ \"$1\" = version ]; then echo 'LibreSSL 3.3.6'; else echo 'LibreSSL 3.3.6'; fi\n",
      );
      const script = verifierScript(
        readFile(join(SCRIPTS, "install-tako.sh")),
        "# END GENERATED RELEASE VERIFIER",
      );
      const result = run(
        "sh",
        ["-eu", "-c", `${script}\ntmp_extract=.\nverify_release_checksum checksum a b target`],
        { cwd: tmp, env: { PATH: `${tmp}:${process.env.PATH}` } },
      );
      expectFail(result);
      expect(result.stderr).toContain("OpenSSL 3.5+ with ML-DSA-65 support");
      expect(result.stderr).toContain("LibreSSL 3.3.6");
    } finally {
      removeTemp(tmp);
    }
  });

  test.skipIf(!hasMlDsa)("both signatures and exact artifact are required", () => {
    const fixture = join(ROOT, "release/test-fixtures");
    for (const [installerName, endMarker] of [
      ["install-tako-server.sh", "sha_url="],
      ["install-tako.sh", "# END GENERATED RELEASE VERIFIER"],
    ] as const) {
      let script = verifierScript(readFile(join(SCRIPTS, installerName)), endMarker);
      for (const name of ["rsa.pem", "ml-dsa-65.pem"]) {
        const productionKey = readFile(join(ROOT, "release", name));
        expect(script).toContain(productionKey);
        script = script.replaceAll(productionKey, readFile(join(fixture, name)));
      }
      const tmp = tempDir();
      try {
        for (const name of ["checksum", "checksum.sig", "checksum.ml-dsa-65.sig"]) {
          copyFile(join(fixture, name), join(tmp, name));
        }
        // Run via `sh -c` so the wrapper script can set tmp_extract.
        const runVerify = (name = "fixture.tar.gz") =>
          run(
            "sh",
            [
              "-eu",
              "-c",
              `${script}\ntmp_extract=.\nverify_release_checksum checksum checksum.sig checksum.ml-dsa-65.sig "$1"`,
              "verify",
              name,
            ],
            { cwd: tmp, timeout: 15_000 },
          );
        expectOk(runVerify(), `${installerName} fixture verification`);
        expect(runVerify().stdout.trim()).toBe("1".repeat(64));
        expectFail(runVerify("wrong.tar.gz"));

        const original = new Map<string, Uint8Array>();
        for (const name of ["checksum", "checksum.sig", "checksum.ml-dsa-65.sig"]) {
          original.set(name, bytes(join(fixture, name)));
        }
        for (const name of ["checksum", "checksum.sig", "checksum.ml-dsa-65.sig"]) {
          const data = original.get(name)!;
          const path = join(tmp, name);
          const tampered = new Uint8Array(data);
          tampered[0] ^= 1;
          const copies = [new Uint8Array(), tampered];
          for (const contents of copies) {
            writeBytes(path, contents);
            expectFail(runVerify());
          }
          writeBytes(path, data);
        }
      } finally {
        removeTemp(tmp);
      }
    }
  });
});

describe("Release verifier roots", () => {
  test("roots match release public keys and rust verifier inputs", () => {
    const rsa = readFile(join(ROOT, "release/rsa.pem"));
    const mldsa = readFile(join(ROOT, "release/ml-dsa-65.pem"));
    for (const name of ["install-tako.sh", "install-tako-server.sh"]) {
      const source = readFile(join(SCRIPTS, name));
      expect(source).toContain(rsa);
      expect(source).toContain(mldsa);
      expect(source).not.toContain("python3");
    }
    const rust = readFile(join(ROOT, "tako/src/release_trust.rs"));
    expect(rust).toContain('include_bytes!("../../release/rsa.pem")');
    expect(rust).toContain('include_bytes!("../../release/ml-dsa-65.pem")');
  });

  test.skipIf(!hasMlDsa)("signing script rejects mismatched keys and malformed manifests", () => {
    const scriptSource = readFile(join(SCRIPTS, "sign-release.sh"));
    const tmp = tempDir();
    try {
      const scripts = join(tmp, "scripts");
      writeFile(join(scripts, "sign-release.sh"), scriptSource);
      // Generate matching test roots so the script's public-key check succeeds.
      const rsaKey = join(tmp, "rsa.key");
      const pqKey = join(tmp, "ml-dsa-65.key");
      expectOk(
        run("openssl", [
          "genpkey",
          "-algorithm",
          "RSA",
          "-pkeyopt",
          "rsa_keygen_bits:3072",
          "-out",
          rsaKey,
        ]),
      );
      expectOk(run("openssl", ["genpkey", "-algorithm", "ML-DSA-65", "-out", pqKey]));
      const rsaPub = join(tmp, "release/rsa.pem");
      const pqPub = join(tmp, "release/ml-dsa-65.pem");
      writeFile(rsaPub, "");
      writeFile(pqPub, "");
      expectOk(run("openssl", ["pkey", "-in", rsaKey, "-pubout", "-out", rsaPub]));
      expectOk(run("openssl", ["pkey", "-in", pqKey, "-pubout", "-out", pqPub]));
      const release = join(tmp, "dist");
      const manifest = `${"a".repeat(64)}  fixture.tar.gz\n`;
      writeFile(join(release, "fixture.tar.gz.sha256"), manifest);

      const env = {
        TAKO_SERVER_RELEASE_SIGNING_KEY_PEM: readFile(rsaKey),
        TAKO_RELEASE_MLDSA65_SIGNING_KEY_PEM: readFile(pqKey),
      };
      const runSign = (overrides: Record<string, string> = {}) =>
        run("sh", [join(scripts, "sign-release.sh"), release], {
          env: { ...env, ...overrides },
          timeout: 30_000,
        });
      const signed = runSign();
      expect(signed.status, signed.stderr).toBe(0);
      expect(existsSync(`${join(release, "fixture.tar.gz.sha256")}.sig`)).toBe(true);
      expect(existsSync(`${join(release, "fixture.tar.gz.sha256")}.ml-dsa-65.sig`)).toBe(true);
      expect(bytes(`${join(release, "fixture.tar.gz.sha256")}.sig`).length).toBe(384);
      expect(bytes(`${join(release, "fixture.tar.gz.sha256")}.ml-dsa-65.sig`).length).toBe(3309);

      // A wrong RSA key must fail before writing anything.
      const otherRsa = join(tmp, "other-rsa.key");
      expectOk(
        run("openssl", [
          "genpkey",
          "-algorithm",
          "RSA",
          "-pkeyopt",
          "rsa_keygen_bits:3072",
          "-out",
          otherRsa,
        ]),
      );
      const badKey = runSign({ TAKO_SERVER_RELEASE_SIGNING_KEY_PEM: readFile(otherRsa) });
      expectFail(badKey);
      expect(badKey.stderr).toContain("does not match");

      // Duplicate entries must be refused.
      writeFile(
        join(release, "fixture.tar.gz.sha256"),
        `${"a".repeat(64)}  fixture.tar.gz\n${"b".repeat(64)}  fixture.tar.gz\n`,
      );
      const duplicate = runSign();
      expectFail(duplicate);
      expect(duplicate.stderr).toContain("duplicate");
    } finally {
      removeTemp(tmp);
    }
  });
});
