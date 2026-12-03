import { describe, expect, it } from "vitest";
import page from "../local-server.html?raw";
import help from "../help.html?raw";
// `?raw` import fails the test run if a published source file is missing.
import compose from "../../infra/local/docker-compose.yml?raw";
import envExample from "../../infra/local/.env.example?raw";
import gpoCmd from "../../infra/local/gpo-install.cmd?raw";

describe("local-server.html (admin guide)", () => {
  it("links the downloadable files and key commands", () => {
    for (const s of [
      "/local/docker-compose.yml",
      "/local/env.example",
      "/local/gpo-install.cmd",
      "/FULL",
      "/SERVER=",
      "RCDESK_AD_CONFIRM",
    ]) {
      expect(page).toContain(s);
    }
  });

  it("has every published source file in infra/local", () => {
    expect(compose.length).toBeGreaterThan(0);
    expect(envExample.length).toBeGreaterThan(0);
    expect(gpoCmd.length).toBeGreaterThan(0);
  });

  it("is linked from help.html", () => {
    expect(help).toContain('href="/local-server.html"');
  });

  it("mentions every RCDESK_* variable from .env.example", () => {
    const names = new Set(envExample.match(/RCDESK_[A-Z0-9_]+/g) ?? []);
    expect(names.size).toBeGreaterThan(0);
    for (const n of names) {
      expect(page, n).toContain(n);
    }
  });
});
