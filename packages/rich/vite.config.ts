import react from "@vitejs/plugin-react";
import type { Plugin } from "vite";
import { defineConfig } from "vitest/config";

import pkg from "./package.json" with { type: "json" };

// Every dependency stays a bare import for the host's bundler to resolve, by
// prefix so `echarts/core` and `react/jsx-runtime` are caught too.
const external = [...Object.keys(pkg.dependencies), ...Object.keys(pkg.peerDependencies)];

// The GLSL grammar's licence isn't on the allowed list, and C++'s imports it, to
// colour GLSL within its strings, as Ruby's imports C++'s. So these three alone are built into the
// package, over a GLSL grammar without rules; what else they import stays the
// host's to resolve. Their licence is in src/LICENSE-grammars.txt.
const OVER_GLSL = ["cpp", "cpp-macro", "ruby"];
const GRAMMAR = /@shikijs\/langs\/(?:dist\/)?([\w-]+)(?:\.mjs)?$/;
const NO_GLSL = "\0no-glsl";

const withoutGlsl: Plugin = {
  name: "without-glsl",
  apply: "build",
  enforce: "pre",
  resolveId(id, importer) {
    const sibling = importer && GRAMMAR.test(importer) ? /^\.\/([\w-]+)\.mjs$/.exec(id)?.[1] : undefined;
    if (sibling === "glsl") return NO_GLSL;
    if (sibling && !OVER_GLSL.includes(sibling)) return { id: `@shikijs/langs/${sibling}`, external: true };
    return null;
  },
  load: (id) => (id === NO_GLSL ? `export default [{ name: "glsl", scopeName: "source.glsl", patterns: [], repository: {} }]` : null),
};

const isExternal = (id: string): boolean =>
  external.some((dep) => id === dep || id.startsWith(`${dep}/`)) && !OVER_GLSL.includes(GRAMMAR.exec(id)?.[1] ?? "");

export default defineConfig({
  plugins: [react(), withoutGlsl],
  // Vitest stubs CSS imports to "" by default; the lane palette and the chart
  // ramps are declared in styles.css and duplicated as literal hex for the
  // standalone exports and the ECharts fallbacks, and a `?raw` import of the
  // stylesheet is what lets a test hold the two to each other.
  test: { css: true },
  build: {
    lib: { entry: "src/index.ts", formats: ["es"], fileName: "index" },
    copyPublicDir: false,
    rolldownOptions: {
      external: isExternal,
      output: { chunkFileNames: "[name]-[hash].js" },
    },
  },
});
