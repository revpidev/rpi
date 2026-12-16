#!/usr/bin/env node
// Regenerates `codemode-description.json` from the pinned upstream checkout
// (`external/pi` @ Pi v1.10.0, 23b38e60). See the sibling README for the
// provenance and the byte-parity test that consumes the fixture.
//
// Usage (Node 22.18+/24 with built-in type stripping):
//   node --experimental-strip-types crates/rpi/tests/fixtures/gen-codemode-description.mjs
//
// No upstream file is modified: the needed sources are copied to a temp
// directory with their `@earendil-works/pi-codemode` imports rewritten to the
// copied package files and `getDocsPath()` stubbed to `PI_PACKAGE_DIR`.

import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../../..");
const upstream = join(repoRoot, "external/pi");
const codemodeSrc = join(upstream, "packages/codemode/src");
const toolSrc = join(upstream, "packages/coding-agent/src/extensions/codemode/tool.ts");

// Both sides render `<packageDir>/docs/codemode.md`; the parity test sets the
// same RPI_PACKAGE_DIR.
process.env.PI_PACKAGE_DIR = "/tmp/rpi-codemode-docs";

const tmp = mkdtempSync(join(tmpdir(), "rpi-codemode-descgen-"));
mkdirSync(join(tmp, "codemode"), { recursive: true });
cpSync(codemodeSrc, join(tmp, "codemode"), { recursive: true });

let source = readFileSync(toolSrc, "utf8");
source = source.replace('import { join } from "node:path";', "");
source = source.replace('import type { AgentTool } from "@earendil-works/pi-agent-core";', "");
source = source.replace('import type { CodemodeJsonSchema, CodemodeTool } from "@earendil-works/pi-codemode";', "");
source = source.replace('from "@earendil-works/pi-codemode/declarations"', 'from "./codemode/declarations.ts"');
source = source.replace('from "@earendil-works/pi-codemode/discovery"', 'from "./codemode/discovery.ts"');
source = source.replace('import { CODEMODE_SOURCE_GRAMMAR } from "@earendil-works/pi-codemode/source";', 'const CODEMODE_SOURCE_GRAMMAR = "";');
source = source.replace('import { type Static, Type } from "typebox";', "const Type = { Object: (v) => v, String: (v) => ({ type: 'string', ...v }) };");
source = source.replace('import { getDocsPath } from "../../config.ts";', 'import { getDocsPath } from "./config-stub.ts";');
source = source.replace(/import type \{[^}]*\} from "[^"]*";/gs, "");
source = source.replace(/import \{[^}]*wrapToolDefinition[^}]*\} from "[^"]*tool-definition-wrapper\.ts";/, "const wrapToolDefinition = (definition) => ({ ...definition });");
source = source.replace('import { SETTINGS_DEFAULTS } from "../../core/settings-defaults.ts";', 'const SETTINGS_DEFAULTS = { codemode: { mode: "on", inlineBudget: 0 } };');
source = source.replace('import { loadCodemodeExecutor } from "./execute.lazy.ts";', "const loadCodemodeExecutor = async () => ({ executeCodemode: async () => ({}) });");
source = source.replace('import { codemodeRenderers } from "./renderer.ts";', "const codemodeRenderers = {};");
source = source.replace('join(getDocsPath(), "codemode.md")', 'getDocsPath() + "/codemode.md"');
source += "\nexport { describeScripts, describeScriptCall };\n";
writeFileSync(join(tmp, "tool.ts"), source);
writeFileSync(
	join(tmp, "config-stub.ts"),
	'import { resolve } from "node:path";\nexport function getDocsPath() { return resolve(process.env.PI_PACKAGE_DIR ?? "/pkg", "docs"); }\n',
);

const toolMod = await import(pathToFileURL(join(tmp, "tool.ts")).href);
const discovery = await import(pathToFileURL(join(tmp, "codemode/discovery.ts")).href);
const declarations = await import(pathToFileURL(join(tmp, "codemode/declarations.ts")).href);

const echo = {
	name: "echo",
	description: "Echo text back.\n\nSecond paragraph.",
	parameters: {
		type: "object",
		properties: { text: { type: "string", description: "Text to echo" } },
		required: ["text"],
		additionalProperties: false,
	},
};
const read = {
	name: "read",
	description: "Read a file.",
	parameters: {
		type: "object",
		properties: { path: { type: "string" } },
		required: ["path"],
		additionalProperties: false,
	},
	outputSchema: { type: "string" },
};
const stats = {
	name: "stats",
	description: "Return structured stats",
	parameters: { type: "object", properties: {}, additionalProperties: false },
	outputSchema: {
		type: "object",
		properties: { files: { type: "number" }, names: { type: "array", items: { type: "string" } } },
		required: ["files", "names"],
	},
};
const processTool = {
	name: "process",
	description: "process tool",
	parameters: { type: "object", properties: {} },
	outputSchema: {
		anyOf: [
			{
				type: "object",
				properties: {
					action: { const: "start" },
					process: { type: "object", properties: { id: { type: "string", description: "Process id" }, pid: { type: "integer" } } },
				},
				required: ["action", "process"],
			},
			{
				type: "object",
				properties: {
					action: { const: "list" },
					processes: { type: "array", items: { type: "object", properties: { id: { type: "string" } } } },
					truncated: { type: "boolean" },
				},
				required: ["action", "processes"],
			},
		],
	},
};
const entriesTool = {
	name: "entries",
	description: "entries tool",
	parameters: { type: "object", properties: {} },
	outputSchema: { type: "array", items: { type: "object", properties: { id: { type: "string" }, size: { type: "integer" } } } },
};
const countTool = {
	name: "count",
	description: "count tool",
	parameters: { type: "object", properties: {} },
	outputSchema: { type: "number" },
};
const mcp = {
	name: "mcp__docs__search",
	description: "Search the docs.",
	parameters: { type: "object", properties: { query: { type: "string" } }, required: ["query"] },
	outputSchema: {
		type: "object",
		properties: {
			content: { type: "array", items: { type: "object" } },
			structuredContent: { type: "object", properties: { hit: { type: "boolean" } }, required: ["hit"] },
			isError: { type: "boolean" },
			_meta: { type: "object" },
		},
		required: ["content"],
	},
};
const reportTool = {
	name: "report",
	description: "report tool",
	parameters: { type: "object", properties: {} },
	outputSchema: {
		$ref: "#/$defs/Report",
		$defs: {
			Report: {
				type: "object",
				properties: { kind: { $ref: "#/$defs/Kind" }, summary: { $ref: "#/$defs/Summary" } },
				required: ["kind", "summary"],
			},
			Kind: { const: "ledger" },
			Summary: { type: "object", properties: { total: { type: "number" } }, required: ["total"] },
		},
	},
};

const content = {
	title: "McpContent",
	type: "object",
	properties: { type: { enum: ["text", "image"] }, text: { type: "string" } },
	required: ["type"],
};
const result = (structured) => ({
	type: "object",
	properties: { content: { type: "array", items: content }, structuredContent: structured },
	required: ["content"],
});
const catalog = {
	namespaces: [
		{ name: "mcp__github", description: "GitHub", instructions: "Repositories are owner/name." },
		{ name: "billing", description: "Invoices", aliases: ["money"] },
	],
	tools: [
		{
			name: "mcp__github__get_release",
			namespace: "mcp__github",
			description: "Get the latest release of a repository. Drafts are left out.",
			inputSchema: {
				type: "object",
				properties: { repo: { type: "string", description: "Repository, e.g. octo/cat." } },
				required: ["repo"],
			},
			outputSchema: result({
				type: "object",
				properties: { tag: { type: "string" }, author: { type: "object", properties: { login: { type: "string" } } } },
			}),
		},
		{
			name: "mcp__github__list_issues",
			namespace: "mcp__github",
			description: "List issues of a repository.",
			inputSchema: {
				type: "object",
				properties: { repo: { type: "string" }, state: { enum: ["open", "closed"] } },
			},
			outputSchema: result({}),
		},
		{
			name: "list_invoices",
			namespace: "billing",
			description: "List invoices of an account.\nPages hold 10; pass next_cursor for the next page.",
			inputSchema: {
				type: "object",
				properties: { account: { type: "string", description: "Account slug" } },
				required: ["account"],
			},
			outputSchema: { type: "object", properties: { amount: { type: "integer", description: "Cents" } } },
		},
		{
			name: "read",
			description: "Read a file.",
			inputSchema: { type: "object", properties: { path: { type: "string" } } },
		},
	],
};

const sectionTool = (name, description, namespace) => ({
	name,
	description,
	inputSchema: { type: "object", properties: {} },
	outputSchema: { type: "string" },
	...(namespace ? { namespace } : {}),
});
const sectionCatalog = {
	tools: [
		sectionTool("read_notes", "Read notes."),
		...["a", "b", "c"].map((suffix) => sectionTool(`mcp__github__${suffix}`, `GitHub ${suffix}.`, "mcp__github")),
		sectionTool("mcp__docs__search", "Search docs.", "mcp__docs"),
		sectionTool("mcp__docs__long", "Long ".repeat(200), "mcp__docs"),
	],
	namespaces: [
		{ name: "mcp__github", description: "GitHub server", instructions: "Long usage guide." },
		{ name: "mcp__docs" },
	],
};
const pendingCatalog = {
	tools: [sectionTool("mcp__docs__search", "Search.", "mcp__docs")],
	namespaces: [
		{ name: "mcp__blender", description: "Blender", pending: true },
		{ name: "mcp__docs", pending: true },
	],
};

const fixture = {
	describeScripts: [true, false].map((models) => ({ models, text: toolMod.describeScripts(models) })),
	describeScriptCalls: [echo, read, stats, processTool, entriesTool, countTool, reportTool].map((tool) => ({
		tool,
		text: toolMod.describeScriptCall(tool) ?? null,
	})),
	describeToolOutputs: [
		["t", { type: "string" }],
		["count", { type: "number" }],
		["entries", entriesTool.outputSchema],
		["process", processTool.outputSchema],
		["stats", stats.outputSchema],
		["mcp", mcp.outputSchema],
		["report", reportTool.outputSchema],
		["missing", undefined],
	].map(([name, outputSchema]) => ({
		name,
		outputSchema: outputSchema ?? null,
		text: declarations.describeToolOutput(name, outputSchema) ?? null,
	})),
	apiCases: [
		{ catalog, args: ["GitHub"], text: discovery.discover(catalog, "api", ["GitHub"]) },
		{ catalog, args: ["mcp__github"], text: discovery.discover(catalog, "api", ["mcp__github"]) },
		{ catalog, args: ["money"], text: discovery.discover(catalog, "api", ["money"]) },
		{ catalog, args: [{ query: "repository issues release invoices file" }], text: discovery.discover(catalog, "api", [{ query: "repository issues release invoices file" }]) },
		{ catalog, args: [{ query: "latest release", limit: 1 }], text: discovery.discover(catalog, "api", [{ query: "latest release", limit: 1 }]) },
		{ catalog, args: [{ query: "invoices account", limit: 1 }], text: discovery.discover(catalog, "api", [{ query: "invoices account", limit: 1 }]) },
		{ catalog, args: [{ namespace: "billing" }], text: discovery.discover(catalog, "api", [{ namespace: "billing" }]) },
		{ catalog, args: [{ query: "invoices", namespace: "billing" }], text: discovery.discover(catalog, "api", [{ query: "invoices", namespace: "billing" }]) },
		{ catalog, args: [{ query: "x", namespace: "nope" }], text: discovery.discover(catalog, "api", [{ query: "x", namespace: "nope" }]) },
		{ catalog, args: [{ tool: "tool_7" }], text: discovery.discover(catalog, "api", [{ tool: "tool_7" }]) },
		{ catalog, args: ["latest release"], text: discovery.discover(catalog, "api", ["latest release"]) },
		{ catalog: pendingCatalog, args: ["mcp__blender"], text: discovery.discover(pendingCatalog, "api", ["mcp__blender"]) },
		{ catalog: pendingCatalog, args: [{ query: "search" }], text: discovery.discover(pendingCatalog, "api", [{ query: "search" }]) },
	],
	sectionCases: [
		{ catalog: sectionCatalog, budget: 0, inline: [], text: discovery.codemodeSection(sectionCatalog, 0) ?? null },
		{ catalog: sectionCatalog, budget: 170, inline: [], text: discovery.codemodeSection(sectionCatalog, 170) ?? null },
		{ catalog: sectionCatalog, budget: 0, inline: ["mcp__docs__long"], text: discovery.codemodeSection(sectionCatalog, 0, new Set(["mcp__docs__long"])) ?? null },
		{ catalog: pendingCatalog, budget: 0, inline: [], text: discovery.codemodeSection(pendingCatalog, 0) ?? null },
		{ catalog: { tools: [], namespaces: [] }, budget: 1000, inline: [], text: discovery.codemodeSection({ tools: [], namespaces: [] }, 1000) ?? null },
	],
	offeredCases: [
		{
			tools: [
				{ name: "read", outputSchema: { type: "string" } },
				{
					name: "bash",
					outputSchema: {
						type: "object",
						properties: { output: { type: "string" }, exitCode: { type: "number" } },
						required: ["output", "exitCode"],
					},
				},
				{ name: "mcp__billing__list_invoices", outputSchema: result({}) },
				{ name: "mcp__dev-radius__search", outputSchema: result({}) },
			],
		},
		{ tools: [{ name: "edit", outputSchema: { type: "string" } }] },
		{ tools: [] },
	].map(({ tools }) => ({ tools, text: discovery.offeredToolsLine(tools) ?? null })),
	searchCases: [
		{ catalog, query: "drafts", limit: 8, within: ["mcp__github"] },
		{ catalog, query: "owner name", limit: 8, within: ["mcp__github"] },
		{ catalog, query: "repository issues release invoices file", limit: 8, within: null },
	].map(({ catalog, query, limit, within }) => {
		const withinNamespaces = within === null ? undefined : catalog.namespaces.filter((namespace) => within.includes(namespace.name));
		const found = discovery.searchCatalog(catalog, query, limit, withinNamespaces).map((tool) => tool.name);
		return { catalog, query, limit, within, names: found };
	}),
};

writeFileSync(join(here, "codemode-description.json"), JSON.stringify(fixture, null, 1));
rmSync(tmp, { recursive: true, force: true });
console.log(`wrote ${join(here, "codemode-description.json")}`);
