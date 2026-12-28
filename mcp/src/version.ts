// The server's version, read from our own package.json so it can't drift.

import { readFileSync } from "node:fs";

// Installed layout (install.sh flattens dist/): package.json sits beside this
// file. Repo and release-tarball layout: one level up from dist/.
const CANDIDATES = ["./package.json", "../package.json"];

export function packageVersion(): string {
  for (const candidate of CANDIDATES) {
    try {
      const pkg = JSON.parse(readFileSync(new URL(candidate, import.meta.url), "utf8"));
      // The name check keeps an unrelated parent package.json from winning.
      if (pkg?.name === "vzt-flow-mcp" && typeof pkg.version === "string") {
        return pkg.version;
      }
    } catch {
      // Missing or unreadable: try the next one. Never fatal.
    }
  }
  return "unknown";
}
