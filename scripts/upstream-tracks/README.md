# Pi target and regression tracks

`pi.json` is the read-only source-of-truth for the v0.1.11 Pi tracks (schema 2). The Git tree IDs are the source-input hashes: they identify the complete trees independently of a mutable branch or working-copy path.

| Track | Tag | Commit | Tree |
|---|---|---|---|
| regression | v1.7.0 | `fb0fe823539f6d04850f6e34748c01f01f212e1f` | `12bd22b80a5e430b42054f55b5cf7885320950fb` |
| target | v1.10.0 | `23b38e60d3506a7fefc2b31db65e680f4d7a8350` | `8a6d2142a5a329ba097d42b491e903166d26173d` |

Verify both tags, their peeled commits and trees, ancestry, and the 3247-commit (2852 first-parent) / 4615-file range:

```bash
python3 scripts/verify-pi-tracks.py
```

Read a target source file or create an out-of-repository snapshot without changing the submodule checkout:

```bash
git -C external/pi show 23b38e60d3506a7fefc2b31db65e680f4d7a8350:<path>
git -C external/pi archive 23b38e60d3506a7fefc2b31db65e680f4d7a8350 | tar -x -C <empty-out-of-repo-dir>
```

Revalidate the remote tag before relying on a newly fetched object. `main` and post-tag commits are not part of either track:

```bash
git -C external/pi ls-remote origin refs/tags/v1.10.0 'refs/tags/v1.10.0^{}'
```

`v1.10.0` is a lightweight tag, so the tag and its peeled commit are the same object; `verify-pi-tracks.py` resolves both through `^{}` and accepts either tag style.

The target tag was checked against ADR-0054 during V111-00 (the v0.1.10 cycle pinned v1.7.0 as its target under ADR-0051; that tag is now the regression track). Any newer stable tag or changed target requires another ADR review; do not edit this configuration to follow `main`.
