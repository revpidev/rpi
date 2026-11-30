# subagents parity report (regression track: pi-subagents v0.88.1 @ 83cf25f8 snapshot, ADR-0051)


## args

- minimal-fresh: MATCH
- fork-session-file: MATCH
- tools-allowlist-with-read-autoprep: MATCH
- tools-empty-no-tools: MATCH
- extensions-declared-disables-ambient: MATCH
- subagentOnly-extensions-ambient: MATCH
- no-session: MATCH
- long-task-file-delivery: MATCH
- thinking-suffix-preserved: MATCH

## args (inline [RPI-OWN] golden)

- te18-exclude-deny-after-allow: MATCH (inline [RPI-OWN] golden)
- te18-exclude-without-allowlist: MATCH (inline [RPI-OWN] golden)

## frontmatter

- scout-upstream: MATCH
- block-list-tools: MATCH
- quoted-and-folded: MATCH
- no-frontmatter: MATCH
- unterminated: MATCH
- unknown-fields-ignored: MATCH
- tools-inherit: MATCH
- tools-false: MATCH
- exclude-tools: MATCH
- bad-frontmatter-invalid-line: MATCH
- thinking-field: MATCH
- comments-in-tool-lists: MATCH
- hash-inside-quoted-and-block-scalars: MATCH
- quoted-tool-names: MATCH
- quoted-block-list-names: MATCH

## final-output

- last-text-part: MATCH
- skip-errored: MATCH
- empty: MATCH
- acceptance-fence-whole-message: MATCH
- toolresult-and-user-ignored: MATCH
- multi-text-parts-join: MATCH
- blank-text-part-skipped: MATCH

## fallback

- overflow-context-length-exceeded: MATCH
- overflow-maximum-context-length: MATCH
- overflow-plain-error-control: MATCH
- overflow-tool-failure-not-overflow: MATCH
- overflow-with-appended-reply-text: MATCH
- provider-stop-reply-text-is-not-classified: MATCH

## model

- empty-registry-passthrough: MATCH
- no-registry-passthrough: MATCH
- explicit-hit-canonicalized: MATCH
- explicit-thinking-suffix-retry: MATCH
- explicit-miss-fails-closed: ATTRIBUTED [rpi-deviation] R19-S10 → V19-03 fields: error
- inherited-miss-passes-through: MATCH
- inherit-sentinel-resolves-parent: MATCH
- empty-model-inherits-parent: MATCH
- candidates-explicit-miss-throws: ATTRIBUTED [rpi-deviation] R19-S10 → V19-03 fields: error
- candidates-configured-miss-deferred-throw: ATTRIBUTED [rpi-deviation] R19-S10 → V19-03 fields: error
- candidates-inherited-passthrough: MATCH
- candidates-empty-chain-no-throw: MATCH
- scoped-token-expands-snapshot: MATCH
- scoped-token-in-snapshot-passes: MATCH
- scoped-token-empty-degrades-inherit: MATCH
- scoped-token-unresolved-fails-closed: MATCH
- scoped-token-agent-rule-candidates: MATCH
- provider-prefixed-catalog-id: MATCH
- huggingface-owner-name-whole-id: MATCH
- scope-renders-eight-patterns: MATCH

## discovery

- user-tree-robustness: MATCH

## notify

- single-basic: MATCH
- run-id-with-handoff: MATCH
- handoff-with-kept-branches: ATTRIBUTED [upstream-semantics] R110-S06 → V110-04 fields: text
- run-id-alone: MATCH
- task-info-with-run-id: MATCH
- parse-legacy-no-run-id: MATCH
- parse-roundtrip-run-id: MATCH
- parse-kept-branch-lines: ATTRIBUTED [upstream-semantics] R110-S06 → V110-04 fields: keptBranches
- parse-non-notify-text: MATCH

## Attribution summary

### upstream-semantics

- notify/handoff-with-kept-branches (R110-S06 → V110-04)
- notify/parse-kept-branch-lines (R110-S06 → V110-04)

### rpi-deviation

- model/explicit-miss-fails-closed (R19-S10 → V19-03)
- model/candidates-explicit-miss-throws (R19-S10 → V19-03)
- model/candidates-configured-miss-deferred-throw (R19-S10 → V19-03)

### unattributed

- (none)


## RESULT: ATTRIBUTED-OK
