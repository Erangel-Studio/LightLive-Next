import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";

const SRC_ROOT = path.resolve(__dirname, "..");

function walkFiles(dir: string, acc: string[] = []): string[] {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name === "__tests__") continue;
      walkFiles(full, acc);
    } else if (/\.(ts|tsx|css)$/.test(entry.name)) {
      acc.push(full);
    }
  }
  return acc;
}

describe("Static design & copy compliance audit", () => {
  it("contains ZERO hardcoded hex color values outside styles/tokens.css", () => {
    const files = walkFiles(SRC_ROOT);
    const hexRegex = /#[0-9a-fA-F]{3,8}\b/g;
    const violations: string[] = [];

    for (const file of files) {
      const rel = path.relative(SRC_ROOT, file);
      if (rel === path.join("styles", "tokens.css")) continue;
      const content = fs.readFileSync(file, "utf8");
      const matches = content.match(hexRegex);
      if (matches && matches.length > 0) {
        violations.push(`${rel}: ${matches.join(", ")}`);
      }
    }

    expect(violations).toEqual([]);
  });

  it("contains ZERO leaked internal jargon (L1, L2, L3, 请求接手, 换源) in visible UI TSX", () => {
    const files = walkFiles(SRC_ROOT).filter((f) => f.endsWith(".tsx"));
    const forbiddenPatterns: Array<{ label: string; regex: RegExp }> = [
      { label: "L1", regex: /\bL1\b/ },
      { label: "L2", regex: /\bL2\b/ },
      { label: "L3", regex: /\bL3[ab]?\b/ },
      { label: "请求接手", regex: /请求接手/ },
      { label: "换源", regex: /换源/ },
    ];

    const violations: string[] = [];
    for (const file of files) {
      const rel = path.relative(SRC_ROOT, file);
      const content = fs.readFileSync(file, "utf8");
      for (const { label, regex } of forbiddenPatterns) {
        if (regex.test(content)) {
          violations.push(`${rel} contains forbidden UI term "${label}"`);
        }
      }
    }

    expect(violations).toEqual([]);
  });

  it("uses ONLY cross-platform safe font weights (400/500/600), never 550 or 650", () => {
    const files = walkFiles(SRC_ROOT);
    const badWeightRegex = /(?:font-weight|fontWeight)\s*:\s*["']?(550|650|700|800|900)\b/;
    const violations: string[] = [];

    for (const file of files) {
      const rel = path.relative(SRC_ROOT, file);
      const content = fs.readFileSync(file, "utf8");
      if (badWeightRegex.test(content)) {
        violations.push(rel);
      }
    }

    expect(violations).toEqual([]);
  });
});
