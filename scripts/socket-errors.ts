// errkit generates six-character IDs. The socket contract uses the catalog
// entry names, so generate the SDK bindings from the same scope.
import { scopes } from "../errkit.json";

const codes = Object.entries(scopes.socket)
  .sort(([a], [b]) => a.localeCompare(b, "en"))
  .map(([name, { description }]) => {
    const variant = name.replace(/(^|_)([a-z0-9])/g, (_, _prefix, letter: string) =>
      letter.toUpperCase(),
    );
    return {
      name,
      variant,
      sentinel: "Err" + variant.replace(/Id(?=[A-Z]|$)/g, "ID"),
      doc: (description ?? name)
        .replace(/^Internal socket: /, "")
        .replace(/\s+/g, " ")
        .replace(/^./, (c) => c.toUpperCase()),
    };
  });

function lines(render: (code: (typeof codes)[number]) => string) {
  return codes.map(render).join("\n");
}

async function write(path: string, body: string) {
  const header = "// Code generated from errkit.json by bun run errors. DO NOT EDIT.";
  await Bun.write(path, header + "\n\n" + body.trim() + "\n");
}

await write(
  "sdk/javascript/src/tako/error-reasons.ts",
  `
export const SOCKET_REASONS = [
${lines(({ name }) => `  "${name}",`)}
] as const;
`,
);

// Keep the sentinel messages in Go. Only wire names and aliases are shared.
const width = Math.max(...codes.map(({ name }) => name.length));
await write(
  "sdk/go/internal/error_codes.go",
  `
package internal

var errorCodes = map[string]error{
${lines(({ name, sentinel }) => `\t${`"${name}":`.padEnd(width + 3)} ${sentinel},`)}
}
`,
);

for (const [path, pkg] of [
  ["sdk/go", "tako"],
  ["sdk/go/workflow", "workflow"],
]) {
  await write(
    `${path}/errors.go`,
    `
package ${pkg}

import "tako.sh/internal"

// Match classified rejections with errors.Is.
var (
${lines(({ sentinel, doc }) => `\t// ${sentinel} — ${doc}\n\t${sentinel} = internal.${sentinel}`)}
)

// ServerError is a request the Tako server rejected. Its Code is the
// machine-readable reason, or empty when the server sent none.
type ServerError = internal.ServerError
`,
  );
}

function wireMethod(method: string) {
  return `    /// The name carried in the socket reply's code field.
    pub const fn ${method}(self) -> &'static str {
        match self {
${lines(({ variant, name }) => `            Self::${variant} => "${name}",`)}
        }
    }`;
}

await write(
  "tako-core/src/error_names.rs",
  `
impl crate::ErrorCode {
${wireMethod("name")}
}
`,
);

await write(
  "sdk/rust/src/error_codes.rs",
  `
/// The machine-readable reason for a classified server rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
${lines(({ variant, doc }) => `    /// ${doc}\n    ${variant},`)}
}

impl ErrorCode {
    pub(crate) const ALL: [Self; ${codes.length}] = [
${lines(({ variant }) => `        Self::${variant},`)}
    ];

${wireMethod("as_str")}
}
`,
);
