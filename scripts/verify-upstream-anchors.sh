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
# that file. No row was fabricated for a vanished symbol.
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
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:50-51@const MAX_CONCURRENT_MODEL_CALLS = 4
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:52-57@const CODEMODE_MEMORY_LIMIT_BYTES = 256
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:88-101@export interface CodemodeNestedCall \{
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:146-152@function toModelInfo
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:176-237@function checkClassifierContext
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:238-258@function checkImagesContext
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:483-506@function truncateOutput
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:327-337@function readCodemodeStore
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:692-697@function isNamespaceName
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:669-741@function createDiscoveryGlobals
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:11@CODEMODE_OPTIONS_PREFIX
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:18-30@CODEMODE_SOURCE_GRAMMAR
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:15-16@const MAX_TIMEOUT_MS
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:32-37@export interface CodemodeSourceOptions
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:39-43@export interface ParsedCodemodeSource
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:45-50@export class CodemodeSourceError
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:52-54@function isSafeInteger
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:10@DEFAULT_INPUT_SCHEMA_MAX_CHARS
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:12@MAX_REF_EXPANSIONS
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:35-44@export interface RenderDeclarationsOptions
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:91-99@export function renderToolSample
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:14-41@export interface CodemodeTool \{
crates/rpi-codemode/src/types.rs@packages/codemode/src/declarations.ts@declarations.ts:76-90@export function renderToolSignature
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:51@export type CodemodeCallStatus
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:51-55@export interface CodemodeCall \{
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:57-65@export type CodemodeErrorKind
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:75-80@export interface CodemodeError \{
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:94-109@export type CodemodeResult
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:135-163@export interface CodemodeSandboxOptions
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:245-254@export interface CodemodeExecuteOptions
crates/rpi-codemode/src/types.rs@packages/codemode/src/runtime/execution.ts@execution.ts:49@const DEFAULT_TIMEOUT_MS
crates/rpi-codemode/src/types.rs@packages/codemode/src/runtime/prelude-source.ts@prelude-source.ts:39-42@export const MAX_OUTPUT_CHARS = 16 \* 1024 \* 1024
crates/rpi-codemode/src/types.rs@packages/codemode/src/runtime/execution.ts@execution.ts:51-61@const RESERVED_GLOBALS
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/execution.ts@execution.ts:145-149@interface PendingCall
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/execution.ts@execution.ts:410-448@private finish
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/execution.ts@execution.ts:112-129@function parseStoreWrites
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/execution.ts@execution.ts:357-365@private handleDone
crates/rpi-codemode/src/runtime/worker.rs@packages/codemode/src/runtime/vm.ts@vm.ts:242-250@const drain =
crates/rpi-codemode/src/runtime/worker.rs@packages/codemode/src/runtime/vm.ts@vm.ts:133-145@function discardOutput
crates/rpi-codemode/src/runtime/worker.rs@packages/codemode/src/runtime/vm.ts@vm.ts:254-296@const bridge = vm.newFunction
crates/rpi-codemode/src/quickjs.rs@packages/codemode/src/runtime/vm.ts@vm.ts:147-151@function describeException
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:33-36@export interface ToolSearchMatch
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:39-61@const STOP_WORDS
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:70-76@function stem
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:71-80@export function tokenize
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:104-126@function schemaText
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:131-141@export function createToolSearchDocument
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:213-261@export class Bm25Ranker
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:264-269@export const toolSearchSchema
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:292-294@function isSearchable
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:300-315@function searchAndLoad
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:320@export const TOOL_SEARCH_DESCRIPTION
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:322-349@export function createToolSearchToolDefinition
crates/rpi/src/extensions/tool_search.rs@packages/coding-agent/src/extensions/tool-search/tool.ts@tool.ts:335@async execute\(_toolCallId
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:144@const CHARS_PER_TOKEN = 4
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:121@export const CODEMODE_DOCS_PATH
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:123-136@function describeGlobals
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:163-179@export interface CodemodeDescriptionOptions
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:180-185@function renderToolSection
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:203-227@function selectCatalog
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:228-276@export function createCodemodeDescription
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:308-318@function describeOutput
crates/rpi/src/extensions/codemode/description.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:354-357@function describeScriptCall
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/core/settings-schema.ts@settings-schema.ts:505@export interface CodemodeSettings
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/index.ts@index.ts:20-30@function readMode
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/core/agent-session.ts@agent-session.ts:1579-1592@getAllTools
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:78-83@export const codemodeSchema
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:164-166@export function getCodemodeCallableTools
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:370-413@function prepareCodemodeLoadout
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:421-443@export function createCodemodeToolDefinition
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:433@exposure: "model-only"
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:437@constrainedSampling: \{ type: "grammar"

crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:14-34@const TAG_KEYWORDS
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:133-153@export function schemaToType
crates/rpi-codemode/src/declarations.rs@packages/codemode/src/declarations.ts@declarations.ts:253-301@function constraintTags
crates/rpi-codemode/src/source.rs@packages/codemode/src/source.ts@source.ts:101-125@export function parseCodemodeSource
crates/rpi-codemode/src/runtime/host.rs@packages/codemode/src/runtime/host.ts@host.ts:20-46@acquireWorker
crates/rpi-codemode/src/types.rs@packages/codemode/src/types.ts@types.ts:149-155@acquireWorker
crates/rpi/src/extensions/codemode/workers.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:55-110@function reserveCodemodeWorker
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:382-406@function joinAdjacentText
crates/rpi/src/extensions/codemode/execute.rs@packages/coding-agent/src/extensions/codemode/execute.ts@execute.ts:549-551@publish\(\);
crates/rpi/src/extensions/mcp/ui.rs@packages/coding-agent/src/extensions/mcp/index.ts@index.ts:1191-1209@await waitForServers
crates/rpi-mcp/src/types.rs@packages/mcp/src/client.ts@client.ts:143-150@function validateCallToolResult
crates/rpi/src/modes/interactive/tool_renderers/render_utils.rs@packages/coding-agent/src/core/tools/render-utils.ts@render-utils.ts:146-170@export function toolTimerText
crates/rpi/src/extensions/mcp/tools.rs@packages/mcp/src/result-schema.ts@result-schema.ts:26-42@export function createMcpResultSchema
crates/rpi/src/extensions/mcp/tools.rs@packages/mcp/src/result-schema.ts@result-schema.ts:62-81@function relocateSchema
crates/rpi/src/extensions/codemode/tool.rs@packages/coding-agent/src/extensions/codemode/tool.ts@tool.ts:416-419@function getScriptReach
ANCHORS

if ((failures > 0)); then
    echo "error: $failures upstream anchor check(s) failed" >&2
    exit 1
fi
echo "ok: upstream anchors verified"