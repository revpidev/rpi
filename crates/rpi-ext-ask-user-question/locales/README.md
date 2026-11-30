# Vendored locale tables

Byte-for-byte copies of upstream
`juicesharp/rpiv-mono` → `packages/rpiv-ask-user-question/locales/*.json`
@ `a410e921cdfb883cea421aad5ebc480a5a06b763` (v2.16.0, the V110-04 rebase
pin under ADR-0051; re-vendored mechanically with `git show <pin>:<path>` —
v2.16.0 adds the `status.blocked` key, R110-TE56, to all nine tables).

- 9 locales: `de`, `en`, `es`, `fr`, `pt`, `pt-BR`, `ru`, `uk`, `zh`.
- `en.json` is the complete key set (31 keys) and the fallback base; the
  other locales are partial overlays merged over English at load
  (`zh.json` additionally carries a `_meta.notes` translator note, which is
  not a UI string).
- `i18n.rs` embeds each file with `include_str!`; no runtime file reads.
- `scripts/ask-user-question-parity/run-parity.mjs` re-checks every file's
  sha256 against the pinned submodule on each run (report section `locales`),
  so drift is caught mechanically.

To refresh after a future upstream pin bump: copy the files, then re-run the
parity harness.
