import { createNextjsFetchHandler } from "tako.sh/nextjs";

export default createNextjsFetchHandler(new URL(import.meta.resolve("next/dist/bin/next")), {
  argv: ["dev", "--webpack", "--hostname", "127.0.0.1"],
  cwd: new URL(".", import.meta.url),
});
