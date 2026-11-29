# Upstream Pin

The behavioral gold standard of this repository is fixed to the following Pi version. **Do not** change it without first establishing an ADR.

| Item | Value |
|------|-------|
| Remote | https://github.com/earendil-works/pi.git |
| Local | `external/pi/` |
| npm version | `1.7.0` (coding-agent; released tag, no unreleased commits included) |
| Git commit | `fb0fe823539f6d04850f6e34748c01f01f212e1f` |
| Short hash | `fb0fe823` |
| Commit message | `Release v1.7.0` |
| Commit date | 2026-11-27 |

Plugin reference pins (move only via the same ADR process; verified by `scripts/verify-upstream.sh`):

| Submodule | Git commit | Upstream tag |
|------|-------|-------|
| `external/pi-subagents` | `83cf25f86b6a70ab917a7e198d0153bc32309f29` | v0.88.1 |
| `external/rpiv-mono` | `ce6d3530410812ca504ec294995581a52170f9e1` | v2.15.0 |
| `external/agent-smart-fetch` | `feb6da001161021df6c2de550f225ed5306a671f` | v0.3.23 |

Upgrade note: v0.1.10 re-baselined (ADR-0051, including the V110-00 startup recheck) from `b4afdddf` (v1.5.2, ADR-0048) to `fb0fe823` (**v1.7.0 tag itself**), spanning 1264 commits (562 on the first-parent release line) / 2267 files (+243082/−24777) across v1.6.0, v1.6.1 and v1.7.0. The reviewed host scope is recorded as upstream-anchor/rpi-location/assertion/scope quadruples in the version requirements of the documentation repository; implementation is split across V110-01 (rpi-ai, catalog, MCP/codemode), V110-02 (coding agent, session, extensions, TUI, durable), V110-03 (subagent stop/interrupt fix), V110-04 (plugin rebase) and V110-05–V110-08 (streaming CPU work). This pin change does not claim that those behaviors are already ported. The V110-00 target/regression configuration fixes the v1.7.0 target tree `12bd22b80a5e430b42054f55b5cf7885320950fb` and the v1.5.2 regression tree `ed418d79cb44d3690f110e1077c4612db033f2c9`; verify both with `python3 scripts/verify-pi-tracks.py`.

The plugin gitlinks above are unchanged by V110-00. ADR-0051 targets pi-subagents v0.90.0 `f8248a7d0851df3dec8313764bd0be89d261003d` (annotated tag object `f6aadec2d069dabd61af55ef89dc1e6cbf3baf02`) and rpiv-mono v2.16.0 `a410e921cdfb883cea421aad5ebc480a5a06b763`; V110-04 switches both atomically after its target/regression dual track, implementation, specification and changelog gates are in place, and re-runs the zero-diff regression for agent-smart-fetch. Post-tag main overflow measured at the V110-00 startup recheck — Pi +29, pi-subagents +43, rpiv-mono +2, smart-fetch +0 — is excluded. Any newer stable tag requires another ADR review and user confirmation. ADR-0048 is now a historical pin record; its non-pin decisions continue except where ADR-0051/0052 explicitly change them. The change requirements, task evidence and design live in the separate documentation repository (not public).

Current baseline: the v0.1.10 development branch pins `fb0fe823` (v1.7.0, 2026-11-27, ADR-0051). Historical baselines: v0.1.9 pinned `b4afdddf` (v1.5.2, 2026-11-10, ADR-0048); v0.1.8 pinned `4a080252f` (v1.4.0, 2026-10-22, ADR-0038); v0.1.7 pinned `abe508e1b` (v1.1.0, 2026-10-07, ADR-0036); v0.1.6 initially pinned `f07218c4d` (v0.87.1, 2026-09-22, ADR-0032), re-baselined mid-cycle to `005af57d8` (v0.99.2, 2026-09-30, ADR-0034) and again to `a13d35a74` (v1.0.0, 2026-10-01, ADR-0035); v0.1.5 pinned `19451accd` (v0.86.1+1, 2026-09-20, ADR-0031; initial pin `d1230ea` v0.86.0+2, ADR-0029, re-pinned in-cycle the same day); v0.1.4 pinned `9841914c` (v0.85.0+, 2026-09-05, ADR-0023); v0.11 pinned `4181f66e` (v0.84.1+, 2026-08-08, ADR-0012); v0.1 pinned `2efa728d` (v0.82.1, 2026-07-27).

Intentional differences established by ADR (outside the gold standard): product endpoint defaults moved to `revpi.dev` (including the Cloudflare Pages deployment in the rpi-pages repository); the override chain and upstream endpoint configurability semantics are unchanged.

Verification:

```bash
cd external/pi && git rev-parse HEAD
# expected: fb0fe823539f6d04850f6e34748c01f01f212e1f
```
