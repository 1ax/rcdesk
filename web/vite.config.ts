import { defineConfig } from "vitest/config";
import { readFileSync } from "node:fs";
import type { Plugin } from "vite";
import { fileURLToPath } from "node:url";

const pkg = JSON.parse(
  readFileSync(fileURLToPath(new URL("./package.json", import.meta.url)), "utf-8"),
) as { version: string };

// Files for the local AD server (slice AD) published on the site as
// /local/<name>. infra/local stays the single source of truth; bytes are
// emitted as-is (gpo-install.cmd keeps its CRLF).
const LOCAL_FILES: Array<[string, string]> = [
  ["docker-compose.yml", "docker-compose.yml"],
  [".env.example", "env.example"],
  ["gpo-install.cmd", "gpo-install.cmd"],
];

function localServerFiles(): Plugin {
  return {
    name: "rcdesk-local-server-files",
    generateBundle() {
      for (const [src, name] of LOCAL_FILES) {
        this.emitFile({
          type: "asset",
          fileName: `local/${name}`,
          source: readFileSync(fileURLToPath(new URL(`../infra/local/${src}`, import.meta.url))),
        });
      }
    },
  };
}

export default defineConfig({
  plugins: [localServerFiles()],
  define: {
    __APP_VERSION__: JSON.stringify(pkg.version),
    // Short commit sha the build was made from, shown in the session panel
    // as `build <id>` (slice 2.6f) so a stale tab left open across a deploy
    // is obvious instead of silently missing new protocol handling. `dev`
    // outside CI (GITHUB_SHA unset), e.g. `npm run dev`/local `npm run build`.
    __BUILD_ID__: JSON.stringify(process.env.GITHUB_SHA?.slice(0, 7) ?? "dev"),
  },
  build: {
    rollupOptions: {
      // Second entry (slice A4): the admin cabinet at /admin.html.
      input: {
        main: fileURLToPath(new URL("./index.html", import.meta.url)),
        admin: fileURLToPath(new URL("./admin.html", import.meta.url)),
        // Third entry: the user guide at /help.html (static, no JS).
        help: fileURLToPath(new URL("./help.html", import.meta.url)),
        // Fourth entry: the local AD server admin guide (static, no JS).
        localServer: fileURLToPath(new URL("./local-server.html", import.meta.url)),
      },
    },
  },
  server: {
    proxy: {
      "/ws": {
        target: "ws://127.0.0.1:8080",
        ws: true,
      },
    },
  },
  test: {
    environment: "node",
  },
});
