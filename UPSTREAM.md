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
| `external/pi-subagents` | `f8248a7d0851df3dec8313764bd0be89d261003d` | v0.90.0 (annotated tag `f6aadec2d069dabd61af55ef89dc1e6cbf3baf02`) |
| `external/rpiv-mono` | `a410e921cdfb883cea421aad5ebc480a5a06b763` | v2.16.0 |
| `external/agent-smart-fetch` | `feb6da001161021df6c2de550f225ed5306a671f` | v0.3.23 |

Upgrade note: v0.1.10 re-baselined (ADR-0051, including the V110-00 startup recheck) from `b4afdddf` (v1.5.2, ADR-0048) to `fb0fe823` (**v1.7.0 tag itself**), spanning 1264 commits (562 on the first-parent release line) / 2267 files (+243082/−24777) across v1.6.0, v1.6.1 and v1.7.0. The reviewed host scope is recorded as upstream-anchor/rpi-location/assertion/scope quadruples in the version requirements of the documentation repository; the implementation was split across V110-01 (rpi-ai, catalog, MCP/codemode), V110-02 (coding agent, session, extensions, TUI, durable), V110-03 (subagent stop/interrupt fix), V110-04 (plugin rebase) and V110-05–V110-08 (streaming CPU work), all completed with independent review by 2026-12-03; the `0.1.10-rc.1` candidate carries the ported behaviors, and `changes/v0.1.10.md` lists them together with the kept rpi variants (`Component::render()` frozen signature, SIGTERM `interrupt`, the ADR-0053 CSI-prefix join). The V110-00 target/regression configuration fixes the v1.7.0 target tree `12bd22b80a5e430b42054f55b5cf7885320950fb` and the v1.5.2 regression tree `ed418d79cb44d3690f110e1077c4612db033f2c9`; verify both with `python3 scripts/verify-pi-tracks.py`.

The plugin gitlinks were switched by V110-04 on 2026-11-30 (ADR-0051 decision 6): pi-subagents v0.88.1 → v0.90.0 (`f8248a7d0851df3dec8313764bd0be89d261003d`, annotated tag object `f6aadec2d069dabd61af55ef89dc1e6cbf3baf02`; 47 commits / 121 files, +2870/−467) and rpiv-mono v2.15.0 → v2.16.0 (`a410e921cdfb883cea421aad5ebc480a5a06b763`; 14 commits / 85 files, +2697/−904), in one commit after the target/regression dual tracks (`scripts/subagents-parity` v0.90.0 / v0.88.1, `scripts/ask-user-question-parity` v2.16.0 / v2.15.0), the implementation, the plugin specifications and the changelog draft were in place; agent-smart-fetch stayed at v0.3.23 and its zero-diff regression was re-run (regenerated fixtures byte-identical, 5/5). Post-tag main overflow measured at the V110-00 startup recheck — Pi +29, pi-subagents +43, rpiv-mono +2, smart-fetch +0 — is excluded; no newer stable tag existed at the V110-04 switch (re-checked 2026-11-30). Any newer stable tag requires another ADR review and user confirmation. ADR-0048 is now a historical pin record; its non-pin decisions continue except where ADR-0051/0052 explicitly change them. The change requirements, task evidence and design live in the separate documentation repository (not public).

Current baseline: the v0.1.10 release line (`0.1.10`, stable 2026-12-08) pins `fb0fe823` (v1.7.0, 2026-11-27, ADR-0051). Historical baselines: v0.1.9 pinned `b4afdddf` (v1.5.2, 2026-11-10, ADR-0048); v0.1.8 pinned `4a080252f` (v1.4.0, 2026-10-22, ADR-0038); v0.1.7 pinned `abe508e1b` (v1.1.0, 2026-10-07, ADR-0036); v0.1.6 initially pinned `f07218c4d` (v0.87.1, 2026-09-22, ADR-0032), re-baselined mid-cycle to `005af57d8` (v0.99.2, 2026-09-30, ADR-0034) and again to `a13d35a74` (v1.0.0, 2026-10-01, ADR-0035); v0.1.5 pinned `19451accd` (v0.86.1+1, 2026-09-20, ADR-0031; initial pin `d1230ea` v0.86.0+2, ADR-0029, re-pinned in-cycle the same day); v0.1.4 pinned `9841914c` (v0.85.0+, 2026-09-05, ADR-0023); v0.11 pinned `4181f66e` (v0.84.1+, 2026-08-08, ADR-0012); v0.1 pinned `2efa728d` (v0.82.1, 2026-07-27).

Intentional differences established by ADR (outside the gold standard): product endpoint defaults moved to `revpi.dev` (including the Cloudflare Pages deployment in the rpi-pages repository); the override chain and upstream endpoint configurability semantics are unchanged.

Verification:

```bash
cd external/pi && git rev-parse HEAD
# expected: fb0fe823539f6d04850f6e34748c01f01f212e1f
```
