/**
 * Flat ESLint configuration for the whole repository.
 *
 * It enforces four things, all part of `mise run lint` and of `mise run check`:
 * strict typescript-eslint rules, TSDoc on every function, class and method
 * (`eslint-plugin-jsdoc`), the module boundaries of `design.md` section 2 (`eslint-plugin-boundaries`),
 * and the rule that pure engine modules touch no GPU or DOM global.
 * `.dependency-cruiser.cjs` enforces the same boundaries in CI; the two must stay in sync.
 */
import { fileURLToPath, URL } from "node:url";

import js from "@eslint/js";
import boundaries from "eslint-plugin-boundaries";
import jsdoc from "eslint-plugin-jsdoc";
import tseslint from "typescript-eslint";

/**
 * Absolute path of the repository root, used as the base for every boundary element pattern.
 */
const ROOT = fileURLToPath(new URL(".", import.meta.url));

/**
 * Module boundary elements. The first matching element wins, so the specific public entries come first.
 * Pure modules are listed by folder or by file; see `packages/engine/AGENTS.md` for the convention.
 */
const ELEMENTS = [
  // File elements: a single file each. `mode: "full"` matches the exact file path.
  { type: "engine-public", pattern: "packages/engine/src/index.ts", mode: "full" },
  { type: "engine-compose", pattern: "packages/engine/src/core/compose.ts", mode: "full" },
  { type: "api-client-public", pattern: "packages/api-client/src/index.ts", mode: "full" },
  {
    type: "engine-pure",
    pattern: [
      "packages/engine/src/clock/engine-clock.ts",
      "packages/engine/src/clock/easing.ts",
      "packages/engine/src/clock/animation-registry.ts",
      "packages/engine/src/clock/frame-demand.ts",
      "packages/engine/src/clock/tween.ts",
      "packages/engine/src/resources/registry.ts",
      "packages/engine/src/resources/vram-lru.ts",
      "packages/engine/src/resources/chunking.ts",
      "packages/engine/src/resources/upload-queue.ts",
      "packages/engine/src/picking/pick-table.ts",
    ],
    mode: "full",
  },
  {
    type: "engine-adapter",
    pattern: [
      "packages/engine/src/clock/frame-loop.ts",
      "packages/engine/src/resources/texture-pool.ts",
      "packages/engine/src/resources/buffer-pool.ts",
      "packages/engine/src/resources/error-scope.ts",
      "packages/engine/src/resources/render-targets.ts",
      "packages/engine/src/picking/pick-service.ts",
    ],
    mode: "full",
  },
  // Folder elements: every file under the folder belongs to the element.
  { type: "engine-core", pattern: "packages/engine/src/core", partialMatch: false },
  {
    type: "engine-pure",
    pattern: "packages/engine/src/{tiles,camera,budget,formats,stats}",
    partialMatch: false,
  },
  { type: "engine-adapter", pattern: "packages/engine/src/{device,workers,log}", partialMatch: false },
  { type: "engine-layer", pattern: "packages/engine/src/layers/*", partialMatch: false, capture: ["layer"] },
  { type: "api-client", pattern: "packages/api-client/src", partialMatch: false },
  { type: "web-ui", pattern: "apps/web/src", partialMatch: false },
];

/**
 * Module boundary policies. Anything not allowed here is disallowed by default, so an engine module
 * cannot import the UI or the API client, and a layer cannot import another layer or the device adapter.
 */
const DEPENDENCY_POLICIES = [
  {
    from: { element: { type: "web-ui" } },
    allow: { to: { element: { type: ["web-ui", "engine-public", "api-client-public"] } } },
  },
  {
    from: { element: { type: "engine-public" } },
    allow: {
      to: {
        element: {
          type: ["engine-public", "engine-compose", "engine-core", "engine-pure", "engine-adapter", "engine-layer"],
        },
      },
    },
  },
  {
    from: { element: { type: "engine-compose" } },
    allow: {
      to: {
        element: { type: ["engine-compose", "engine-core", "engine-pure", "engine-adapter", "engine-layer"] },
      },
    },
  },
  {
    from: { element: { type: "engine-core" } },
    allow: { to: { element: { type: ["engine-core", "engine-pure"] } } },
  },
  {
    from: { element: { type: "engine-pure" } },
    allow: { to: { element: { type: ["engine-pure", "engine-core"] } } },
  },
  {
    from: { element: { type: "engine-adapter" } },
    allow: { to: { element: { type: ["engine-adapter", "engine-core", "engine-pure"] } } },
  },
  {
    from: { element: { type: "engine-layer" } },
    allow: {
      to: [
        { element: { type: "engine-layer", captured: { layer: "{{from.element.captured.layer}}" } } },
        { element: { type: ["engine-core", "engine-pure"] } },
      ],
    },
  },
  {
    from: { element: { type: "api-client-public" } },
    allow: { to: { element: { type: ["api-client-public", "api-client"] } } },
  },
  {
    from: { element: { type: "api-client" } },
    allow: { to: { element: { type: ["api-client", "api-client-public"] } } },
  },
];

/**
 * Browser and GPU globals that pure engine modules must not reference. Pure modules receive these
 * capabilities through interfaces in `core/`, which the composition root wires to the adapters.
 */
const GPU_AND_DOM_GLOBALS = [
  "window",
  "document",
  "navigator",
  "self",
  "performance",
  "requestAnimationFrame",
  "cancelAnimationFrame",
  "requestIdleCallback",
  "Worker",
  "OffscreenCanvas",
  "HTMLElement",
  "HTMLCanvasElement",
  "ImageBitmap",
  "createImageBitmap",
  "GPU",
  "GPUAdapter",
  "GPUDevice",
  "GPUQueue",
  "GPUBuffer",
  "GPUTexture",
  "GPUTextureView",
  "GPUSampler",
  "GPUCommandEncoder",
  "GPUCommandBuffer",
  "GPUComputePassEncoder",
  "GPURenderPassEncoder",
  "GPURenderPipeline",
  "GPUComputePipeline",
  "GPUBindGroup",
  "GPUBindGroupLayout",
  "GPUPipelineLayout",
  "GPUShaderModule",
  "GPUCanvasContext",
  "GPUBufferUsage",
  "GPUTextureUsage",
  "GPUMapMode",
  "GPUShaderStage",
].map((name) => ({ name, message: "Pure engine modules must not use GPU or DOM globals; inject them via core/." }));

/**
 * Glob patterns of the files that must stay pure: pure folders, pure files and every layer planner.
 */
const PURE_FILES = [
  "packages/engine/src/{tiles,camera,budget,formats,stats}/**/*.ts",
  "packages/engine/src/clock/{engine-clock,easing,animation-registry,frame-demand,tween}.ts",
  "packages/engine/src/resources/{registry,vram-lru,chunking,upload-queue}.ts",
  "packages/engine/src/picking/pick-table.ts",
  "packages/engine/src/layers/*/planner.ts",
];

/**
 * Node.js globals available to repository JS/MJS scripts and hooks.
 */
const NODE_GLOBALS = {
  AbortController: "readonly",
  AbortSignal: "readonly",
  Buffer: "readonly",
  TextDecoder: "readonly",
  TextEncoder: "readonly",
  URL: "readonly",
  URLSearchParams: "readonly",
  WebSocket: "readonly",
  clearInterval: "readonly",
  clearTimeout: "readonly",
  console: "readonly",
  fetch: "readonly",
  globalThis: "readonly",
  performance: "readonly",
  process: "readonly",
  setInterval: "readonly",
  setTimeout: "readonly",
  structuredClone: "readonly",
};

/**
 * CommonJS globals available to `.cjs` configuration files.
 */
const CJS_GLOBALS = {
  __dirname: "readonly",
  __filename: "readonly",
  exports: "writable",
  module: "readonly",
  require: "readonly",
};

/**
 * Relative path of the TypeScript projects that the import resolver uses to map package names
 * (for example `@wowmap/engine`) to their entry files.
 */
const TS_PROJECTS = ["apps/web/tsconfig.json", "packages/*/tsconfig.json", "api/tsconfig.json"];

/**
 * TSDoc rules: every function, class and method is documented, with `@param`, `@returns` and `@throws`.
 */
const TSDOC_RULES = {
  "jsdoc/require-jsdoc": [
    "error",
    {
      publicOnly: false,
      checkConstructors: true,
      // Inline callbacks (arrow functions passed as arguments) are not required; the rule is applied to
      // named functions, classes and methods. Arrow functions bound to a name are reviewed by the reviewer agent.
      require: {
        FunctionDeclaration: true,
        FunctionExpression: false,
        ArrowFunctionExpression: false,
        ClassDeclaration: true,
        ClassExpression: true,
        MethodDefinition: true,
      },
    },
  ],
  "jsdoc/require-description": "error",
  "jsdoc/require-param": ["error", { checkDestructured: true }],
  "jsdoc/require-param-description": "error",
  "jsdoc/check-param-names": "error",
  "jsdoc/require-returns": ["error", { checkConstructors: false }],
  "jsdoc/require-returns-description": "error",
  "jsdoc/require-throws": "error",
  "jsdoc/check-tag-names": ["error", { definedTags: ["remarks"] }],
  "jsdoc/no-undefined-types": "off",
};

export default tseslint.config(
  {
    ignores: [
      "**/dist/**",
      "**/node_modules/**",
      "**/target/**",
      "**/coverage/**",
      "**/.stryker-tmp/**",
      "**/.svelte-kit/**",
      ".me/**",
      "docs/**",
      "db/**",
      "tools/log-viewer/**",
      // Scripts copied verbatim from the agent-infrastructure generator and hash-checked in
      // `.claude/references/.generated.json`. The repository's own hooks in `.claude/hooks/` stay linted.
      ".claude/hooks/block-dangerous-commands.mjs",
      ".claude/hooks/block-protected-paths.mjs",
      ".claude/hooks/lint-changed-file.mjs",
      ".claude/hooks/test-hooks.mjs",
      ".claude/scripts/**",
      ".claude/skills/pl-review-pr/scripts/**",
      ".claude/skills/pl-address-review/scripts/**",
    ],
  },

  js.configs.recommended,

  {
    files: ["**/*.ts"],
    extends: [...tseslint.configs.strictTypeChecked],
    languageOptions: {
      parserOptions: {
        projectService: true,
        tsconfigRootDir: ROOT,
      },
    },
    rules: {
      "@typescript-eslint/restrict-template-expressions": [
        "error",
        {
          allowAny: false,
          allowBoolean: false,
          allowNever: false,
          allowNullish: false,
          allowNumber: true,
          allowRegExp: false,
        },
      ],
    },
  },

  {
    files: ["api/test/**/*.ts", "api/vitest.config.ts"],
    languageOptions: {
      parserOptions: {
        projectService: false,
        project: ["./api/tsconfig.test.json"],
        tsconfigRootDir: ROOT,
      },
    },
  },

  {
    files: ["**/*.{js,mjs,cjs}"],
    extends: [tseslint.configs.disableTypeChecked],
    languageOptions: {
      globals: NODE_GLOBALS,
    },
  },

  {
    files: ["**/*.cjs"],
    languageOptions: {
      globals: CJS_GLOBALS,
    },
  },

  {
    files: ["**/*.{ts,js,mjs,cjs}"],
    plugins: { jsdoc, boundaries },
    settings: {
      "boundaries/root-path": ROOT,
      "boundaries/elements": ELEMENTS,
      "import/resolver": { typescript: { project: TS_PROJECTS } },
      jsdoc: {
        tagNamePreference: {
          template: "typeParam",
        },
      },
    },
    rules: {
      ...TSDOC_RULES,
      "boundaries/dependencies": [
        "error",
        {
          default: "disallow",
          checkAllOrigins: false,
          policies: DEPENDENCY_POLICIES,
        },
      ],
    },
  },

  {
    files: PURE_FILES,
    rules: {
      "no-restricted-globals": ["error", ...GPU_AND_DOM_GLOBALS],
    },
  },
);
