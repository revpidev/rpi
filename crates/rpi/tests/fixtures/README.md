# codemode description parity fixture

`codemode-description.json` is generated from the pinned upstream
(`external/pi` @ `23b38e60`, Pi v1.10.0) with
`packages/coding-agent/src/extensions/codemode/tool.ts` (`describeScripts`,
`describeScriptCall`), `packages/codemode/src/declarations.ts`
(`describeToolOutput`) and `packages/codemode/src/discovery.ts`
(`discover`, `codemodeSection`, `offeredToolsLine`, `searchCatalog`).

Regenerate with Node's built-in type stripping (Node 22.18+/24):

```bash
node --experimental-strip-types crates/rpi/tests/fixtures/gen-codemode-description.mjs
```

The generator is self-contained. It never modifies an upstream file: it
copies `packages/codemode/src` to a temp directory, rewrites the
`@earendil-works/pi-codemode` imports of a copied `tool.ts` to those files,
stubs `getDocsPath()` to read `PI_PACKAGE_DIR` (`/tmp/rpi-codemode-docs`), runs
the upstream functions and writes the fixture. The Rust test
(`crates/rpi/tests/e2e_env/codemode_parity_test.rs`) sets the same
`RPI_PACKAGE_DIR`, then asserts the ported renderer and discovery layer
produce byte-identical text (V111-03 R2-K02/K03 hard-parity surface).
