# Upstream Pin

The behavioral gold standard of this repository is fixed to the following Pi version. **Do not** change it without first establishing an ADR.

| Item | Value |
|------|-------|
| Remote | https://github.com/earendil-works/pi.git |
| Local | `external/pi/` |
| npm version | `1.10.0` (coding-agent; released tag, no unreleased commits included) |
| Git commit | `23b38e60d3506a7fefc2b31db65e680f4d7a8350` |
| Short hash | `23b38e60` |
| Commit message | `Release v1.10.0` |
| Commit date | 2026-12-11 |

Plugin reference pins (move only via the same ADR process; verified by `scripts/verify-upstream.sh`):

| Submodule | Git commit | Upstream tag |
|------|-------|-------|
| `external/pi-subagents` | `f8248a7d0851df3dec8313764bd0be89d261003d` | v0.90.0 (annotated tag `f6aadec2d069dabd61af55ef89dc1e6cbf3baf02`) |
| `external/rpiv-mono` | `a410e921cdfb883cea421aad5ebc480a5a06b763` | v2.16.0 |
| `external/agent-smart-fetch` | `feb6da001161021df6c2de550f225ed5306a671f` | v0.3.23 (annotated tag `6994efbef693d0b4b8d66845e24a58b039fc74f0`) |

Upgrade note: v0.1.11 re-baselined (ADR-0054, including the V111-00 startup recheck) from `fb0fe823` (v1.7.0, ADR-0051) to `23b38e60` (**v1.10.0 tag itself**), spanning 3247 commits (2852 on the first-parent release line) / 4615 files (+676310/−147245) across v1.8.0, v1.9.0, v1.9.1 and v1.10.0. The reviewed host scope is recorded as upstream-anchor/rpi-location/assertion/scope quadruples in the version requirements of the documentation repository; it is implemented across V111-01 (rpi-ai, catalog, MCP/codemode), V111-02 (rpi-mcp), V111-03 (rpi-codemode), V111-04 (coding agent, session, extensions, llama.cpp, platform), V111-05 (rpi-tui), V111-06 (rpi-durable) and V111-07 (plugin zero-diff regression, KI-31, documentation and the `0.1.11-rc.1` candidate preparation). The V111-00 target/regression configuration fixes the v1.10.0 target tree `8a6d2142a5a329ba097d42b491e903166d26173d` and the v1.7.0 regression tree `12bd22b80a5e430b42054f55b5cf7885320950fb`; verify both with `python3 scripts/verify-pi-tracks.py`.

The plugin gitlinks above are unchanged by V111-00 and stayed unchanged through V111-07. ADR-0054 keeps pi-subagents v0.90.0 `f8248a7d0851df3dec8313764bd0be89d261003d` (annotated tag object `f6aadec2d069dabd61af55ef89dc1e6cbf3baf02`), rpiv-mono v2.16.0 `a410e921cdfb883cea421aad5ebc480a5a06b763` and agent-smart-fetch v0.3.23 `feb6da001161021df6c2de550f225ed5306a671f` (annotated tag object `6994efbef693d0b4b8d66845e24a58b039fc74f0`); V111-07 re-ran their zero-diff regression (pi-subagents v0.90.0 target and v0.88.1 regression tracks ATTRIBUTED-OK with the same three attributed `rpi-deviation` model cases, ask-user-question v2.16.0 target and v2.15.0 regression MATCH, smart-fetch v0.3.23 target fixtures regenerated 5/5 byte-identical with 14 replay tests passing) and validated the seven first-party plugins (plan-mode keeps the live `<model>` option, statusline aggregates `pi.appendUsage()` through `ctx.sessionStats`, subagents does not call `appendUsage`, and the L0 load tests pass). If pi-subagents publishes a v0.91.0 (or newer) stable tag during v0.1.11, ADR-0054 decision 2 requires amending the ADR and adding a plugin rebase task instead of following unreleased `main`. Post-tag main overflow measured at the V111-00 startup recheck — Pi +1405, pi-subagents +89, rpiv-mono +2, smart-fetch +0 — is excluded. Any newer stable tag requires another ADR review and user confirmation. ADR-0051 is now a historical pin record; its non-pin decisions continue except where ADR-0052/0053/0054 explicitly change them. The change requirements, task evidence and design live in the separate documentation repository (not public).

Current baseline: the v0.1.11 candidate (`0.1.11-rc.1`) pins `23b38e60` (v1.10.0, 2026-12-11, ADR-0054). Historical baselines: v0.1.10 pinned `fb0fe823` (v1.7.0, 2026-11-27, ADR-0051); v0.1.9 pinned `b4afdddf` (v1.5.2, 2026-11-10, ADR-0048); v0.1.8 pinned `4a080252f` (v1.4.0, 2026-10-22, ADR-0038); v0.1.7 pinned `abe508e1b` (v1.1.0, 2026-10-07, ADR-0036); v0.1.6 initially pinned `f07218c4d` (v0.87.1, 2026-09-22, ADR-0032), re-baselined mid-cycle to `005af57d8` (v0.99.2, 2026-09-30, ADR-0034) and again to `a13d35a74` (v1.0.0, 2026-10-01, ADR-0035); v0.1.5 pinned `19451accd` (v0.86.1+1, 2026-09-20, ADR-0031; initial pin `d1230ea` v0.86.0+2, ADR-0029, re-pinned in-cycle the same day); v0.1.4 pinned `9841914c` (v0.85.0+, 2026-09-05, ADR-0023); v0.11 pinned `4181f66e` (v0.84.1+, 2026-08-08, ADR-0012); v0.1 pinned `2efa728d` (v0.82.1, 2026-07-27).

Intentional differences established by ADR (outside the gold standard): product endpoint defaults moved to `revpi.dev` (including the Cloudflare Pages deployment in the rpi-pages repository); the override chain and upstream endpoint configurability semantics are unchanged.

Verification:

```bash
cd external/pi && git rev-parse HEAD
# expected: 23b38e60d3506a7fefc2b31db65e680f4d7a8350
```
