import { defineConfig } from "astro/config";
import { readdirSync, statSync } from "node:fs";
import { readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { SNIPPET_THEME } from "./src/config/snippet-theme.ts";
import sitemap from "@astrojs/sitemap";
import { context7SearchLink } from "./src/config/context7-ask.ts";
import { normalizeCanonicalPath } from "./src/utils/canonical";

const workspaceRoot = fileURLToPath(new URL("..", import.meta.url));
const websiteRoot = fileURLToPath(new URL(".", import.meta.url));
const pagesRoot = fileURLToPath(new URL("./src/pages", import.meta.url));
const defaultLastModified = statSync(path.join(websiteRoot, "public")).mtime;
function walkFiles(dir: string): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const fullPath = path.join(dir, entry.name);

    if (entry.isDirectory()) {
      return walkFiles(fullPath);
    }

    return [fullPath];
  });
}

function toRoutePath(filePath: string): string | null {
  const relativePath = path.relative(pagesRoot, filePath).replaceAll(path.sep, "/");
  const withoutPageExtension = relativePath.replace(/\.(astro|md|mdx|html|js|ts)$/u, "");
  const routePath =
    withoutPageExtension === "index"
      ? "/"
      : withoutPageExtension.endsWith("/index")
        ? `/${withoutPageExtension.slice(0, -"/index".length)}`
        : `/${withoutPageExtension}`;

  if (routePath.includes("[") || routePath === "/404" || routePath === "/500") {
    return null;
  }

  if (routePath.endsWith(".xml") || routePath.endsWith(".json") || routePath.endsWith(".txt")) {
    return routePath;
  }

  return normalizeCanonicalPath(routePath);
}

const pageLastModified = new Map<string, Date>();
for (const filePath of walkFiles(pagesRoot)) {
  const routePath = toRoutePath(filePath);
  if (routePath) pageLastModified.set(routePath, statSync(filePath).mtime);
}

// Astro builds the main site; the build script mounts Blume output at dist/docs.
export default defineConfig({
  site: "https://tako.sh",
  output: "static",

  markdown: {
    shikiConfig: {
      theme: SNIPPET_THEME,
    },
  },

  vite: {
    optimizeDeps: {
      exclude: ["@resvg/resvg-js"],
    },
    server: {
      proxy: {
        "/docs": "http://localhost:4322",
      },
      fs: {
        allow: [workspaceRoot],
      },
    },
  },

  integrations: [
    {
      name: "context7-ask",
      hooks: {
        "astro:build:done": async ({ dir }) => {
          const headersFile = new URL("_headers", dir);
          const headers = await readFile(headersFile, "utf8");
          await writeFile(
            headersFile,
            headers.replace("/*\n", `/*\n  Link: ${context7SearchLink}\n`),
          );
        },
      },
    },
    sitemap({
      customSitemaps: ["https://tako.sh/docs/sitemap.xml"],
      serialize(item) {
        const itemUrl = new URL(item.url);
        const pathname = normalizeCanonicalPath(itemUrl.pathname);
        itemUrl.pathname = pathname;
        return {
          ...item,
          url: itemUrl.toString(),
          lastmod: (pageLastModified.get(pathname) ?? defaultLastModified).toISOString(),
        };
      },
    }),
  ],
});
