import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import ts from "typescript";

// Compile each consumer separately so its module augmentations stay local.
export function testTypes(name: string, source: string) {
  test(
    name,
    () => {
      const root = resolve(import.meta.dir, "..");
      const configPath = join(root, "tsconfig.json");
      const config = ts.readConfigFile(configPath, ts.sys.readFile);
      if (config.error)
        throw new Error(ts.flattenDiagnosticMessageText(config.error.messageText, "\n"));
      const parsed = ts.parseJsonConfigFileContent(
        config.config,
        ts.sys,
        root,
        { noEmit: true },
        configPath,
      );
      const dir = mkdtempSync(join(root, ".tmp-typecheck-"));
      try {
        const file = join(dir, "consumer.ts");
        writeFileSync(file, source);
        const program = ts.createProgram([file], parsed.options);
        const diagnostics = [...parsed.errors, ...ts.getPreEmitDiagnostics(program)];
        expect(
          ts.formatDiagnosticsWithColorAndContext(diagnostics, {
            getCanonicalFileName: (file) => file,
            getCurrentDirectory: () => root,
            getNewLine: () => "\n",
          }),
        ).toBe("");
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    },
    45_000,
  );
}
