# Pi target and regression tracks

`pi.json` is the read-only source-of-truth for the v0.1.10 Pi tracks (schema 2). The Git tree IDs are the source-input hashes: they identify the complete trees independently of a mutable branch or working-copy path.

| Track | Tag | Commit | Tree |
|---|---|---|---|
| regression | v1.5.2 | `b4afdddf44e059c67ccf5097e5317d913521b470` | `ed418d79cb44d3690f110e1077c4612db033f2c9` |
| target | v1.7.0 | `fb0fe823539f6d04850f6e34748c01f01f212e1f` | `12bd22b80a5e430b42054f55b5cf7885320950fb` |

Verify both tags, their peeled commits and trees, ancestry, and the 1264-commit (562 first-parent) / 2267-file range:

```bash
python3 scripts/verify-pi-tracks.py
```

Read a target source file or create an out-of-repository snapshot without changing the submodule checkout:

```bash
git -C external/pi show fb0fe823539f6d04850f6e34748c01f01f212e1f:<path>
git -C external/pi archive fb0fe823539f6d04850f6e34748c01f01f212e1f | tar -x -C <empty-out-of-repo-dir>
```

Revalidate the remote tag before relying on a newly fetched object. `main` and post-tag commits are not part of either track:

```bash
git -C external/pi ls-remote origin refs/tags/v1.7.0 'refs/tags/v1.7.0^{}'
```

`v1.7.0` is a lightweight tag, so the tag and its peeled commit are the same object; `verify-pi-tracks.py` resolves both through `^{}` and accepts either tag style.

The target tag was checked against ADR-0051 during V110-00 (the v0.1.9 cycle pinned v1.5.2 as its target under ADR-0048; that tag is now the regression track). Any newer stable tag or changed target requires another ADR review; do not edit this configuration to follow `main`.
