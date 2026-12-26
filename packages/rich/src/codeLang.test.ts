import { build, type Rolldown } from "vite";
import { describe, expect, it } from "vitest";

import { diffLine, GRAMMARS, grammarLoader, resolveLang } from "./codeLang";

describe("resolveLang", () => {
  it("names the language from the fence word, its aliases and any case", () => {
    expect(resolveLang("ts", "")).toEqual({ grammar: "typescript", label: "TypeScript" });
    expect(resolveLang("TypeScript", "")).toEqual({ grammar: "typescript", label: "TypeScript" });
    expect(resolveLang("rs", "").grammar).toBe("rust");
    expect(resolveLang("py", "").grammar).toBe("python");
    expect(resolveLang("bash", "").grammar).toBe("shellscript");
    expect(resolveLang("sh", "").grammar).toBe("shellscript");
    expect(resolveLang("yml", "").grammar).toBe("yaml");
    expect(resolveLang("golang", "").grammar).toBe("go");
    expect(resolveLang("tsx", "").grammar).toBe("tsx");
    expect(resolveLang("sql", "").grammar).toBe("sql");
    expect(resolveLang("toml", "").grammar).toBe("toml");
    expect(resolveLang("json", "").grammar).toBe("json");
  });

  it("draws diff from its lines, with no grammar", () => {
    expect(resolveLang("diff", "")).toEqual({ grammar: null, label: "Diff", diff: true });
    expect(resolveLang("patch", "").diff).toBe(true);
  });

  it("keeps an unknown fence word as the label and draws it plain", () => {
    expect(resolveLang("brainfudge", "+++")).toEqual({ grammar: null, label: "brainfudge" });
    expect(resolveLang("x".repeat(40), "").label).toHaveLength(24);
  });

  it("never resolves a prototype member", () => {
    for (const word of ["constructor", "__proto__", "toString", "hasOwnProperty"]) {
      expect(resolveLang(word, "").grammar).toBeNull();
      expect(grammarLoader(word)).toBeUndefined();
    }
  });

  it("guesses only JSON for a bare fence", () => {
    expect(resolveLang(null, '{"a": [1, 2]}')).toEqual({ grammar: "json", label: "JSON" });
    expect(resolveLang(null, "[1, 2]").grammar).toBe("json");
    expect(resolveLang(null, '{"a": ')).toEqual({ grammar: null, label: "Text" });
    expect(resolveLang(null, "const a = 1;")).toEqual({ grammar: null, label: "Text" });
    expect(resolveLang(null, "42").grammar).toBeNull();
  });
});

describe("grammars", () => {
  // Each loader is a literal import so the host's bundler splits it; this holds
  // every one to a module that really registers the grammar under that name.
  it("every loader registers the grammar it is listed under", async () => {
    for (const name of GRAMMARS) {
      const mod = await grammarLoader(name)!();
      expect(
        mod.default.map((g) => g.name),
        name,
      ).toContain(name);
    }
  }, 20_000);
});

const SOURCES = import.meta.glob<string>("../node_modules/@shikijs/langs/dist/*.mjs", { query: "?raw", import: "default" });

describe("the grammars in the package", () => {
  // As a host resolves it: what the build has in it, and what it leaves to the
  // host with all that imports in turn.
  it("are neither nginx's nor GLSL's, whose licences aren't on the allowed list", async () => {
    const built = await build({ configFile: "vite.config.ts", logLevel: "error", build: { write: false } });
    const { output } = (Array.isArray(built) ? built[0] : built) as Rolldown.RolldownOutput;
    const chunks = output.filter((o) => o.type === "chunk");
    const reached = new Set(chunks.flatMap((c) => [...c.imports, ...c.dynamicImports]).flatMap((id) => /^@shikijs\/langs\/(.+)$/.exec(id)?.[1] ?? []));
    for (const name of reached) {
      const source = await SOURCES[`../node_modules/@shikijs/langs/dist/${name}.mjs`]!();
      for (const [, next] of source.matchAll(/from '\.\/([\w-]+)\.mjs'/g)) reached.add(next!);
    }
    // One a block can be in, and one that only others import.
    expect([...reached]).toEqual(expect.arrayContaining(["rust", "postcss"]));
    for (const name of ["glsl", "nginx"]) {
      expect([...reached]).not.toContain(name);
      expect(chunks.map((c) => c.code).join("\n")).not.toMatch(new RegExp(`(keyword|storage|support)[\\w.-]*\\.${name}\\b`));
    }
    expect(resolveLang("nginx", "")).toEqual({ grammar: null, label: "nginx" });
    expect(resolveLang("cpp", "").grammar).toBe("cpp");
  }, 60_000);
});

describe("diffLine", () => {
  it("colours added, removed, hunk and header lines", () => {
    expect(diffLine("+new")).toBe("add");
    expect(diffLine("-old")).toBe("del");
    expect(diffLine("@@ -1,2 +1,2 @@")).toBe("hunk");
    expect(diffLine("+++ b/src/a.ts")).toBe("meta");
    expect(diffLine("--- a/src/a.ts")).toBe("meta");
    expect(diffLine("diff --git a/x b/x")).toBe("meta");
    expect(diffLine(" context")).toBeNull();
    expect(diffLine("")).toBeNull();
  });
});
