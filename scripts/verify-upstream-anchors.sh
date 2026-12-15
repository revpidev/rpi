#!/usr/bin/env bash
# Verifies the upstream line anchors cited by the codemode/tool_search source
# comments (V16-07 review O-E).
#
# Earlier pin bumps moved these lines repeatedly. The v1.4.0 -> v1.5.2 bump
# (V19-00, ADR-0048) moved them again; the table below was relocated by symbol
# against the b4afdddf checkout. V18-03 removed MCP_TYPESCRIPT_PREAMBLE and
# mcpStructuredContentSchema with their upstream counterparts. The v1.5.2 ->
# v1.7.0 bump (V110-00, ADR-0051) moved eight anchors: six relocated by symbol
# inside the same files, and the two MCP result-schema symbols
# (createMcpResultSchema, relocateSchema) moved upstream into
# packages/mcp/src/result-schema.ts (commit 1acc72acd), so their rows now bind
# that file. The v1.7.0 -> v1.10.0 bump (V111-00, ADR-0054) relocated the
# remaining rows against the 23b38e60 checkout: tool-search ranking symbols
# moved to packages/codemode/src/ranking.ts, the codemode description helpers
# were replaced by packages/codemode/src/discovery.ts, and symbols that no
# longer exist upstream are commented out below with the owning follow-up
# task (V111-03). No row was fabricated for a vanished symbol.
# This check binds each
# comment to the pinned checkout in both directions:
#   1. the rpi source still cites the expected `(<basename>:<range>)`, and
#   2. the cited range in external/pi still contains the expected symbol.
#
# Row format: <rpi file>@<path under external/pi>@<cited anchor>@<regex>
# Lines starting with `#` and empty lines are skipped. The one anchor outside
# external/pi (quickjs-wasi `src/index.ts:1041-1046` in
# runtime/worker.rs) is intentionally not in the table: the vendored package
# ships no TypeScript source to check against.
#
# Exit code 0 on success, 1 with a diagnostic per failure.
set -euo pipefail

cd "$(dirname "$0")/.."

if [[ ! -d external/pi ]]; then
    echo "error: external/pi is not checked out (run from a full checkout)" >&2
    exit 1
fi

failures=0

check() {
    local rpi="$1" up="$2" anchor="$3" regex="$4"
    # The anchor may sit bare in a parenthetical (`(..., host.ts:22)`) or on a
    # continuation line, so match the literal anchor followed by a
    # non-digit/non-hyphen boundary instead of requiring `(anchor)`.
    local anchor_pattern
    anchor_pattern="$(printf '%s' "$anchor" | sed 's/\./\\./g')([^0-9-]|$)"
    if ! grep -qE "$anchor_pattern" "$rpi"; then
        echo "error: $rpi does not cite $anchor" >&2
        failures=$((failures + 1))
    fi
    local range="${anchor#*:}"
    local start="${range%%-*}"
    local end="${range##*-}"
    if ! awk -v s="$start" -v e="$end" 'NR >= s && NR <= e' "external/pi/$up" | grep -qE "$regex"; then
        echo "error: external/pi/$up:$start-$end does not contain /$regex/" >&2
        failures=$((failures + 1))
    fi
}

while IFS='@' read -r rpi up anchor regex; do
    if [[ -z "$rpi" || "$rpi" == \#* ]]; then
        continue
    fi
    check "$rpi" "$up" "$anchor" "$regex"
done <<'ANCHORS'
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:59@const MAX_CONCURRENT_MODEL_CALLS = 4
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:65@const CODEMODE_MEMORY_LIMIT_BYTES = 256
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:106-118@export interface CodemodeNestedCall \{
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:155-159@function toModelInfo
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:185-244@function checkClassifierContext
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:247-265@function checkImagesContext
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:491-514@function truncateOutput
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:335-345@function readCodemodeStore
# V111-00: isNamespaceName was removed in v1.10.0 (names.ts pendingNamespaceOf supersedes it; V111-03 takes over)
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:841-876@function createDiscoveryGlobals
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:11@CODEMODE_OPTIONS_PREFIX
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:22-30@CODEMODE_SOURCE_GRAMMAR
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:15-16@const MAX_TIMEOUT_MS
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:32-37@export interface CodemodeSourceOptions
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:39-43@export interface ParsedCodemodeSource
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:45-50@export class CodemodeSourceError
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:52-54@function isSafeInteger
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:10@DEFAULT_INPUT_SCHEMA_MAX_CHARS
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:12@MAX_REF_EXPANSIONS
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:35-38@export interface RenderDeclarationsOptions
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:91-97@export function renderToolSample
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:14-41@export interface CodemodeTool \{
crates/rpi-codemode/src/types.rs@packages/codemode/src/declarations.ts@declarations.ts:76-85@export function renderToolSignature
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:51@export type CodemodeCallStatus
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:53-57@export interface CodemodeCall \{
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:59-73@export type CodemodeErrorKind
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:75-80@export interface CodemodeError \{
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:94-109@export type CodemodeResult
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:135-163@export interface CodemodeSandboxOptions
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:247-270@export interface CodemodeExecuteOptions
crates/rpi-codemode/src/types.rs@packages/codemode/src/runtime/execution.ts@execution.ts:49@const DEFAULT_TIMEOUT_MS
crates/rpi-codemode/src/types.rs@packages/codemode/src/runtime/prelude-source.ts@prelude-source.ts:50@export const MAX_OUTPUT_CHARS = 16 \* 1024 \* 1024
crates/rpi-codemode/src/types.rs@packages/codemode/src/runtime/execution.ts@execution.ts:51-61@const RESERVED_GLOBALS
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/execution.ts@execution.ts:145-149@interface PendingCall
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/execution.ts@execution.ts:426-464@private finish
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/execution.ts@execution.ts:112-129@function parseStoreWrites
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/execution.ts@execution.ts:365-373@private handleDone
crates/rpi-codemode/src/runtime/worker.rs@packages/codemode/src/runtime/vm.ts@vm.ts:242-250@const drain =
crates/rpi-codemode/src/runtime/worker.rs@packages/codemode/src/runtime/vm.ts@vm.ts:133-145@function discardOutput
crates/rpi-codemode/src/runtime/worker.rs@packages/codemode/src/runtime/vm.ts@vm.ts:254-296@const bridge = vm.newFunction
crates/rpi-codemode/src/quickjs.rs@packages/codemode/src/runtime/vm.ts@vm.ts:147-151@function describeException
# V111-00: ToolSearchMatch was removed in v1.10.0 (tool_search uses searchCatalog; V111-03 takes over)
crates/rpi/src/extensions/tool_search.rs@packages/codemode/src/ranking.ts@ranking.ts:120-142@const STOP_WORDS
crates/rpi/src/extensions/tool_search.rs@packages/codemode/src/ranking.ts@ranking.ts:163-168@function stem
crates/rpi/src/extensions/tool_search.rs@packages/codemode/src/ranking.ts@ranking.ts:145-160@export function tokenize
crates/rpi/src/extensions/tool_search.rs@packages/codemode/src/ranking.ts@ranking.ts:206-227@function schemaText
# V111-00: createToolSearchDocument was removed in v1.10.0 (toolSearchText/indexDocument in ranking.ts; V111-03 takes over)
# V111-00: Bm25Ranker was removed in v1.10.0 (rankDocuments in ranking.ts; V111-03 takes over)
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:20-25@export const toolSearchSchema
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:48-50@function isSearchable
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:56-84@function searchAndLoad
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:90@export const TOOL_SEARCH_DESCRIPTION
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:92-118@export function createToolSearchToolDefinition
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:105@async execute\(_toolCallId
crates/rpi/src/extensions/codemode/description.rs@packages/codemode/src/discovery.ts@discovery.ts:77@const CHARS_PER_TOKEN = 4
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:134@export const CODEMODE_DOCS_PATH
# V111-00: describeGlobals was removed in v1.10.0 (CODEMODE_DESCRIPTION in discovery.ts; V111-03 takes over)
# V111-00: CodemodeDescriptionOptions was removed in v1.10.0 (codemodeSection in discovery.ts; V111-03 takes over)
# V111-00: renderToolSection was removed in v1.10.0 (codemodeSection in discovery.ts; V111-03 takes over)
# V111-00: selectCatalog was removed in v1.10.0 (selectDeclarations in discovery.ts; V111-03 takes over)
# V111-00: createCodemodeDescription was removed in v1.10.0 (CODEMODE_DESCRIPTION + codemodeSection in discovery.ts; V111-03 takes over)
# V111-00: describeOutput was removed in v1.10.0 (describeToolOutput in declarations.ts; V111-03 takes over)
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:210-214@function describeScriptCall
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/core/settings-schema.ts@settings-schema.ts:508@export interface CodemodeSettings
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/index.ts@index.ts:26-28@function readMode
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/core/agent-session.ts@agent-session.ts:1625-1638@getAllTools
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:96-100@export const codemodeSchema
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:162-164@export function getCodemodeCallableTools
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:222-242@function prepareCodemodeLoadout
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:244-267@export function createCodemodeToolDefinition
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:255@exposure: "model-only"
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:261@constrainedSampling: \{ type: "grammar"
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:14-26@const TAG_KEYWORDS
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:210-216@export function schemaToType
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:335-383@function constraintTags
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:101-125@export function parseCodemodeSource
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/host.ts@host.ts:20-75@acquireWorker
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:155@acquireWorker
crates/rpi/src/extensions/codemode/workers.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:87-107@function reserveCodemodeWorker
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:390-414@function joinAdjacentText
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:559@publish\(\);
crates/rpi/src/extensions/mcp/ui.rs@packages/coding-agent/src/extensions/mcp/index.ts@index.ts:1306@await waitForServers
crates/rpi-mcp/src/types.rs@packages/mcp/src/client.ts@client.ts:232-237@function validateCallToolResult
crates/rpi/src/modes/interactive/tool_renderers/render_utils.rs@packages/coding-agent/src/core/tools/render-utils.ts@render-utils.ts:146-164@export function toolTimerText
crates/rpi/src/extensions/mcp/tools.rs@packages/mcp/src/result-schema.ts@result-schema.ts:28-44@export function createMcpResultSchema
crates/rpi/src/extensions/mcp/tools.rs@packages/mcp/src/result-schema.ts@result-schema.ts:64-83@function relocateSchema
# V111-00: getScriptReach was removed in v1.10.0 (reachesTools returns []; V111-03 takes over)

ANCHORS

if ((failures > 0)); then
    echo "error: $failures upstream anchor check(s) failed" >&2
    exit 1
fi
echo "ok: upstream anchors verified"