import { expect, test } from "bun:test";
import {
  cpSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { tmpdir } from "node:os";
import ts from "typescript";

const repo = resolve(import.meta.dirname, "../../..");
const binary = process.env["TAKO_BIN"] ?? join(repo, "target/debug/tako");
const cargo = Bun.which("cargo");
const bash = Bun.which("bash");

type Result = { code: number; stdout: string; stderr: string };

function command(cwd: string, args: string[], env: Record<string, string> = {}): Result {
  const child = Bun.spawnSync(args, {
    cwd,
    env: { ...process.env, ...env },
    stdout: "pipe",
    stderr: "pipe",
  });
  return {
    code: child.exitCode ?? 1,
    stdout: child.stdout.toString(),
    stderr: child.stderr.toString(),
  };
}

function must(result: Result, label: string): string {
  expect(result.code, `${label}\n${result.stdout}\n${result.stderr}`).toBe(0);
  return result.stdout;
}

function executable(output: string, name: string): string {
  const found = output
    .split("\n")
    .flatMap((line) => {
      try {
        const message = JSON.parse(line) as { executable?: string | null };
        return message.executable ? [message.executable] : [];
      } catch {
        return [];
      }
    })
    .find((path) => path.endsWith(`/${name}`));
  expect(found, `no executable for ${name} in ${output}`).toBeDefined();
  return found!;
}

test.skipIf(!cargo || !bash)(
  "Rust handlers dispatch, export schemas, and keep their public name across a rename",
  async () => {
    const root = mkdtempSync(join(tmpdir(), "tako-rust-sdk-"));
    const app = join(root, "users");
    const targetDir = join(repo, "target", "rust-macros-e2e");
    const env = {
      CARGO_TARGET_DIR: targetDir,
      CARGO_PROFILE_DEV_DEBUG: "0",
      TAKO_HOME: join(root, ".tako-home"),
    };
    let server: ReturnType<typeof Bun.spawn> | undefined;
    try {
      cpSync(join(repo, "e2e/fixtures/rust/users/app"), app, { recursive: true });
      const manifestPath = join(app, "Cargo.toml");
      const manifest = readFileSync(manifestPath, "utf8").replace(
        'path = "../../../../../sdk/rust"',
        `path = ${JSON.stringify(join(repo, "sdk/rust"))}`,
      );
      writeFileSync(manifestPath, manifest);

      must(command(app, [cargo!, "test", "--quiet"], env), "downstream handler tests");

      must(command(app, [binary, "--ci", "gen"], env), "first tako gen");
      const generated = JSON.parse(readFileSync(join(app, "tako-schema.json"), "utf8"));
      expect(generated["x-tako"]["app"]).toBe("users");
      expect(generated["x-tako"]["primitives"]).toEqual(
        expect.arrayContaining([
          {
            kind: "handler",
            name: "lookup",
            input: { $ref: "#/$defs/InputLookupInput" },
            result: { $ref: "#/$defs/OutputLookupOutput" },
          },
        ]),
      );
      expect(generated["$defs"]["InputLookupInput"]["properties"]["userId"]).toEqual({
        type: "string",
      });
      expect(generated["$defs"]["OutputLookupOutput"]["properties"]["displayName"]).toEqual({
        type: "string",
      });

      // A Rust consumer without an exporter still generates DTOs inside a
      // Bun workspace.
      writeFileSync(join(root, "bun.lock"), "");
      const rustConsumer = join(root, "rust-consumer");
      mkdirSync(join(rustConsumer, "src"), { recursive: true });
      writeFileSync(
        join(rustConsumer, "Cargo.toml"),
        `[package]\nname = "rust-consumer"\nversion = "0.0.0"\nedition = "2024"\n\n[workspace]\n\n[dependencies]\ntako = { path = ${JSON.stringify(join(repo, "sdk/rust"))} }\n`,
      );
      writeFileSync(
        join(rustConsumer, "tako.toml"),
        'name = "rust-consumer"\nschemas = ["../users/tako-schema.json"]\n',
      );
      must(
        command(rustConsumer, [binary, "--ci", "gen"], env),
        "Rust consumer tako gen",
      );
      const rustImports = readFileSync(join(rustConsumer, "tako_imports.rs"), "utf8");
      expect(rustImports).toContain("USERS_LOOKUP_HANDLER_ADDRESS");
      expect(rustImports).toContain("UsersLookupHandlerInput");

      // Schema export works from a consumer that enables only `tako/schema`:
      // no Tokio, Axum, port binding, or live credentials.
      const schemaOnly = join(root, "schema-only");
      mkdirSync(join(schemaOnly, "src"), { recursive: true });
      writeFileSync(
        join(schemaOnly, "Cargo.toml"),
        `[package]\nname = "schema-only"\nversion = "0.0.0"\nedition = "2024"\n\n[workspace]\n\n[dependencies]\nschemars = "1.2"\nserde = { version = "1", features = ["derive"] }\ntako = { path = ${JSON.stringify(join(repo, "sdk/rust"))}, default-features = false, features = ["schema"] }\n`,
      );
      writeFileSync(
        join(schemaOnly, "src/main.rs"),
        `use serde::{Deserialize, Serialize};\n\n#[derive(Deserialize, schemars::JsonSchema)]\nstruct Input {\n    #[serde(rename = "userId")]\n    user_id: String,\n}\n\n#[derive(Serialize, schemars::JsonSchema)]\nstruct Output {\n    display_name: String,\n}\n\n#[tako::handler("lookup")]\nasync fn lookup(input: Input) -> Result<Output, std::io::Error> {\n    Ok(Output { display_name: input.user_id })\n}\n\nfn main() {\n    let registry = tako::handler::Registry::new([lookup_handler()]).unwrap();\n    tako::schema::Application::new("minimal")\n        .handlers(&registry)\n        .print()\n        .unwrap();\n}\n`,
      );
      const schemaOnlyRun = command(schemaOnly, [cargo!, "run", "--quiet"], env);
      must(schemaOnlyRun, "schema-only exporter");
      const minimal = JSON.parse(schemaOnlyRun.stdout);
      expect(minimal["x-tako"]["app"]).toBe("minimal");
      expect(minimal["x-tako"]["primitives"][0]["name"]).toBe("lookup");
      expect(minimal["$defs"]["OutputOutput"]).toBeDefined();

      // Renaming the Rust function keeps the public address declared at the handler.
      const libraryPath = join(app, "src/lib.rs");
      const library = readFileSync(libraryPath, "utf8")
        .replace("pub async fn lookup(", "pub async fn find_user(")
        .replace("users::lookup_handler()", "users::find_user_handler()")
        .replace("users::lookup(", "users::find_user(");
      writeFileSync(libraryPath, library);
      must(command(app, [binary, "--ci", "gen"], env), "tako gen after rename");
      const renamed = JSON.parse(readFileSync(join(app, "tako-schema.json"), "utf8"));
      expect(renamed["x-tako"]["primitives"][0]["name"]).toBe("lookup");
      expect(renamed["$defs"]["InputLookupInput"]).toEqual(generated["$defs"]["InputLookupInput"]);

      // A downstream app with the quickstart dependency set compiles both entry forms.
      const entry = join(root, "entry");
      mkdirSync(join(entry, "src/bin"), { recursive: true });
      writeFileSync(
        join(entry, "Cargo.toml"),
        `[package]\nname = "entry"\nversion = "0.0.0"\nedition = "2024"\n\n[workspace]\n\n[dependencies]\naxum = "0.8"\ntokio = { version = "1", features = ["full"] }\ntako = { path = ${JSON.stringify(join(repo, "sdk/rust"))}, features = ["axum"] }\n`,
      );
      writeFileSync(
        join(entry, "src/bin/router_main.rs"),
        `use axum::{routing::get, Router};\n\n#[tako::axum::main]\nasync fn main() -> Router {\n    Router::new().route("/", get(|| async { "router" }))\n}\n`,
      );
      writeFileSync(
        join(entry, "src/bin/result_main.rs"),
        `use axum::{routing::get, Router};\n\n#[tako::axum::main]\nasync fn main() -> Result<Router, std::io::Error> {\n    Ok(Router::new().route("/", get(|| async { "result" })))\n}\n`,
      );
      writeFileSync(
        join(entry, "src/bin/fails.rs"),
        `#[tako::axum::main]\nasync fn main() -> Result<axum::Router, std::io::Error> {\n    Err(std::io::Error::other("startup fixture failed"))\n}\n`,
      );
      must(command(entry, [cargo!, "build", "--quiet", "--bins"], env), "quickstart entry forms");
      // A renamed dependency, a one-argument Result alias, and a raw function
      // identifier all resolve in the generated expansions.
      const renamedCrate = join(root, "renamed-dependency");
      mkdirSync(join(renamedCrate, "src/bin"), { recursive: true });
      mkdirSync(join(renamedCrate, "examples"), { recursive: true });
      writeFileSync(
        join(renamedCrate, "Cargo.toml"),
        `[package]\nname = "renamed"\nversion = "0.0.0"\nedition = "2024"\n\n[workspace]\n\n[dependencies]\naxum = "0.8"\ntokio = { version = "1", features = ["full"] }\n\n[target.'cfg(unix)'.dependencies]\nruntime = { package = "tako", path = ${JSON.stringify(join(repo, "sdk/rust"))}, features = ["axum"] }\n`,
      );
      writeFileSync(
        join(renamedCrate, "tako.toml"),
        'name = "renamed"\ncontainer = "Dockerfile"\n',
      );
      writeFileSync(
        join(renamedCrate, "package.json"),
        '{"name":"renamed"}\n',
      );
      writeFileSync(
        join(renamedCrate, "src/lib.rs"),
        `type HandlerResult = std::io::Result<Vec<String>>;\ntype AppResult<T> = std::io::Result<T>;\n\n#[runtime::handler("alias")]\npub async fn r#match(input: String) -> HandlerResult {\n    Ok(vec![input])\n}\n\n#[runtime::handler("alias2")]\npub async fn generic(input: String) -> AppResult<String> {\n    Ok(input)\n}\n\n#[runtime::handler("alias3")]\npub async fn opaque(input: String) -> Result<String, impl std::error::Error> {\n    Ok::<_, std::io::Error>(input)\n}\n\npub mod aliases {\n    type Result = std::io::Result<String>;\n\n    #[runtime::handler("alias4")]\n    pub async fn aliased(input: String) -> Result {\n        Ok(input)\n    }\n}\n`,
      );
      writeFileSync(
        join(renamedCrate, "src/bin/entry.rs"),
        `use axum::{Router, routing::get};\n\ntype AppResult<T> = std::io::Result<T>;\n\n#[runtime::axum::main]\nasync fn main() -> AppResult<Router> {\n    let _ = renamed::match_handler();\n    Ok(Router::new().route("/", get(|| async { "renamed" })))\n}\n`,
      );
      writeFileSync(
        join(renamedCrate, "src/bin/non_generic_entry.rs"),
        `use axum::{Router, routing::get};\n\ntype AppRouter = Router;\ntype AppResult = std::io::Result<AppRouter>;\n\n#[runtime::axum::main]\nasync fn main() -> AppResult {\n    Ok(Router::new().route("/", get(|| async { "non-generic" })))\n}\n`,
      );
      writeFileSync(
        join(renamedCrate, "src/bin/router_alias.rs"),
        `use axum::Router;\n\ntype AppRouter = Router;\n\n#[runtime::axum::main]\nasync fn main() -> AppRouter {\n    Router::new()\n}\n`,
      );
      writeFileSync(
        join(renamedCrate, "src/bin/renamed_import.rs"),
        `use axum::Router as App;\n\n#[runtime::axum::main]\nasync fn main() -> App {\n    App::new()\n}\n`,
      );
      writeFileSync(
        join(renamedCrate, "examples/tako_schema.rs"),
        `fn main() {\n    let registry = runtime::handler::Registry::new([renamed::match_handler(), renamed::generic_handler(), renamed::opaque_handler(), renamed::aliases::aliased_handler()]).unwrap();\n    runtime::schema::Application::new("renamed")\n        .handlers(&registry)\n        .print()\n        .unwrap();\n}\n`,
      );
      must(
        command(renamedCrate, [cargo!, "build", "--quiet", "--bins"], env),
        "renamed tako dependency and Result alias",
      );
      must(
        command(renamedCrate, [binary, "--ci", "gen"], env),
        "renamed tako gen",
      );
      const renamedSchema = JSON.parse(
        readFileSync(join(renamedCrate, "tako-schema.json"), "utf8"),
      );
      expect(renamedSchema["x-tako"]["app"]).toBe("renamed");
      expect(renamedSchema["x-tako"]["primitives"][0]["name"]).toBe("alias");
      expect(renamedSchema["x-tako"]["primitives"][0]["result"]["type"]).toBe("array");
      expect(renamedSchema["x-tako"]["primitives"][0]["result"]["items"]["type"]).toBe(
        "string",
      );

      const failure = command(entry, [cargo!, "run", "--quiet", "--bin", "fails"], {
        ...env,
        HOST: "127.0.0.1",
        PORT: "0",
      });
      expect(failure.code).not.toBe(0);
      expect(failure.stderr).toContain("application startup failed");

      writeFileSync(
        join(entry, "src/bin/invalid.rs"),
        `#[tako::axum::main]\nasync fn main() -> &'static str {\n    "not a router"\n}\n`,
      );
      const invalid = command(entry, [cargo!, "build", "--bin", "invalid"], env);
      expect(invalid.code).not.toBe(0);
      expect(invalid.stderr).toContain(
        "`#[tako::axum::main]` expects `-> axum::Router` or `-> Result<axum::Router, E>`",
      );
      expect(invalid.stderr).toContain("src/bin/invalid.rs:2");
      rmSync(join(entry, "src/bin/invalid.rs"));

      // A JavaScript consumer compiles against the schema the Rust declaration exported.
      const consumer = join(root, "web");
      mkdirSync(join(consumer, "node_modules"), { recursive: true });
      symlinkSync(join(repo, "sdk/javascript"), join(consumer, "node_modules/tako.sh"));
      writeFileSync(
        join(consumer, "package.json"),
        '{"name":"web","private":true,"type":"module"}',
      );
      writeFileSync(
        join(consumer, "tako.toml"),
        'name = "web"\nruntime = "bun"\napp_root = "."\nschemas = ["../users/tako-schema.json"]\n',
      );
      must(command(consumer, [binary, "--ci", "gen"], env), "consumer tako gen");
      const imports = readFileSync(join(consumer, "tako.imports.ts"), "utf8");
      expect(imports).toContain("UsersLookupHandler");
      expect(imports).toContain("displayName");
      const mainPath = join(consumer, "main.ts");
      writeFileSync(
        mainPath,
        'import { call } from "tako.sh";\nconst user = await call("users.lookup", { userId: "u1" });\nuser.displayName satisfies string;\n// @ts-expect-error the required userId field is checked\ncall("users.lookup", {});\n',
      );
      const program = ts.createProgram([mainPath, join(consumer, "tako.d.ts")], {
        strict: true,
        skipLibCheck: true,
        noEmit: true,
        types: [],
        target: ts.ScriptTarget.ESNext,
        module: ts.ModuleKind.ESNext,
        moduleResolution: ts.ModuleResolutionKind.Bundler,
      });
      expect(
        ts
          .getPreEmitDiagnostics(program)
          .map((diagnostic) => ts.flattenDiagnosticMessageText(diagnostic.messageText, "\n")),
      ).toEqual([]);

      // Run the built app the way Tako does: bootstrap on fd 3 and readiness on fd 4.
      const build = command(
        app,
        [cargo!, "build", "--message-format=json", "--quiet", "--bin", "users"],
        env,
      );
      must(build, "build users binary");
      const usersBinary = executable(build.stdout, "users");
      // Bash creates anonymous pipes for the SDK's inherited descriptors.
      // Forward one readiness line because macOS Bash can keep its pipe open across exec.
      const launcher = `exec 3< <(printf '%s' "$1") 4> >(IFS= read -r port && printf '%s\\n' "$port") >&2
exec "$2"`;
      const child = Bun.spawn(
        [bash!, "-ec", launcher, "bash", '{"token":"secret","secrets":{}}', usersBinary],
        {
          env: { ...process.env, HOST: "127.0.0.1", PORT: "0" },
          stdout: "pipe",
          stderr: "pipe",
        },
      );
      server = child;
      const stderr = new Response(child.stderr).text();
      const startupTimeout = setTimeout(() => child.kill("SIGKILL"), 10_000);
      let readiness: string;
      try {
        readiness = await new Response(child.stdout).text();
      } finally {
        clearTimeout(startupTimeout);
      }
      const port = Number(readiness.trim());
      if (!Number.isInteger(port) || port < 1 || port > 65_535) {
        child.kill("SIGKILL");
        throw new Error(
          `Rust fixture did not report a valid readiness port (exit ${await child.exited}, output ${JSON.stringify(readiness)})\n${await stderr}`,
        );
      }
      const status = await fetch(`http://127.0.0.1:${port}/status`, {
        headers: { host: "users.tako", "x-tako-internal-token": "secret" },
        signal: AbortSignal.timeout(10_000),
      });
      expect(status.status).toBe(200);
      expect(status.headers.get("x-tako-internal-token")).toBe("secret");
      expect(await status.json()).toMatchObject({ status: "healthy" });

      const request = async (
        path: string,
        init: RequestInit & { host?: string; token?: string | null } = {},
      ) => {
        const headers = new Headers(init.headers);
        headers.set("host", init.host ?? "users.tako");
        if (init.token !== null) {
          headers.set("x-tako-internal-token", init.token ?? "secret");
        }
        return fetch(`http://127.0.0.1:${port}${path}`, { ...init, headers });
      };
      const calls = async () => (await request("/calls", { host: "example.com" })).text();
      const call = (name: string, input: unknown) =>
        request("/network", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ name, request: { operation: "call", input } }),
        });

      expect(await calls()).toBe("0");
      const invoked = await call("lookup", { userId: "u1" });
      expect(invoked.status).toBe(200);
      expect(invoked.headers.get("x-tako-internal-token")).toBe("secret");
      expect(await invoked.json()).toEqual({
        status: "ok",
        data: { displayName: "user:u1" },
      });
      expect(await calls()).toBe("1");

      const malformed = await call("lookup", { userId: 7 });
      expect(malformed.status).toBe(400);
      expect((await malformed.json()).code).toBe("invalid_request");
      expect(await calls()).toBe("1");

      const rawInvalid = await request("/network", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: "{",
      });
      expect(rawInvalid.status).toBe(400);

      const unknown = await call("missing", { userId: "u1" });
      expect(unknown.status).toBe(404);
      expect((await unknown.json()).message).toBe("Unknown network handler");

      const unsupported = await request("/network", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          name: "lookup",
          request: { operation: "publish" },
        }),
      });
      expect(unsupported.status).toBe(400);

      const failed = await call("fail", { userId: "u1" });
      expect(failed.status).toBe(500);
      const failedBody = await failed.json();
      expect(failedBody.message).toBe("Network invocation failed");
      expect(JSON.stringify(failedBody)).not.toContain("LookupError");

      const oversized = await call("lookup", { userId: "u".repeat(1024 * 1024) });
      expect(oversized.status).toBe(413);

      const denied = await request("/network", {
        method: "POST",
        token: "wrong",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          name: "lookup",
          request: { operation: "call", input: { userId: "u1" } },
        }),
      });
      expect(denied.status).toBe(403);
      expect(denied.headers.get("x-tako-internal-token")).toBeNull();
      expect(await calls()).toBe("1");

      const publicNetwork = await request("/network", { host: "example.com" });
      expect(publicNetwork.status).toBe(200);
      expect(await publicNetwork.text()).toBe("public network route");

      const final = await call("lookup", { userId: "u2" });
      expect(await final.json()).toEqual({
        status: "ok",
        data: { displayName: "user:u2" },
      });
      expect(await calls()).toBe("2");
    } finally {
      if (server) {
        server.kill("SIGKILL");
        await server.exited;
      }
      rmSync(root, { recursive: true, force: true });
    }
  },
  300_000,
);
