#!/usr/bin/env node
// Convert pi's published typed model catalog (models.all.json, schema v6) into
// GoshCoder's data/catalog.json shape: { provider: { modelId: Model } }, chat
// models only, compact JSON, no trailing newline (as the current file).
//
// pi HEAD no longer commits model values: packages/ai/src/providers/data/*.json
// is gitignored and filled by `catalog/generate.ts` (network: models.dev v2,
// OpenRouter, Vercel AI Gateway, NVIDIA, Radius) or hydrated from the catalog
// pinned in nix/model-catalog.json. This script consumes that pinned catalog,
// which is exactly what a pi HEAD checkout hydrates from:
//
//   REV=$(jq -r .revision reference/earendil-works_pi/nix/model-catalog.json)
//   curl -sS -o models.all.json "https://pi.dev/api/models/revisions/$REV?types=chat,image,classifier"
//   echo "${REV#sha256-}  models.all.json" | sha256sum -c
//
// Usage (GoshCoder keeps pi's pre-1.0.3 Azure provider id):
//   node pi-catalog-to-goshcoder.mjs --input models.all.json --revision "$REV" \
//        --goshcoder <repo or worktree> --output <dir outside it> \
//        --rename azure=azure-openai-responses [--keep-unknown-fields]
//
// Writes <dir>/catalog.json and <dir>/report.json and prints a summary: the
// diff against the repo's current data/catalog.json, fields llm::Model does
// not read, compat keys new to GoshCoder, and which catalog_extra.json entries
// pi now carries and which catalog_overrides.json fields it now restates or no
// longer has a target for (both fail catalog.rs tests or loading).
//
// pi's providers are converted as they are. The ones GoshCoder no longer has
// (REMOVED_PROVIDERS in src/catalog.rs: openai-codex, github-copilot) stay in
// catalog.json and are dropped when it is loaded, so this file never needs
// editing by hand for them; catalog_extra.json, catalog_overrides.json and
// catalog_retired.json must not name them.

import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

// Fields llm::Model (src/llm.rs) deserializes; serde ignores the rest.
const KNOWN_FIELDS = [
	"id",
	"name",
	"api",
	"provider",
	"baseUrl",
	"reasoning",
	"thinkingLevelMap",
	"input",
	"cost",
	"contextWindow",
	"maxTokens",
	"samplingParams",
	"headers",
	"compat",
];

function parseArgs(argv) {
	const args = { rename: {}, keepUnknown: false };
	for (let i = 0; i < argv.length; i++) {
		const arg = argv[i];
		const next = () => {
			const value = argv[++i];
			if (value === undefined) throw new Error(`${arg} needs a value`);
			return value;
		};
		if (arg === "--input") args.input = resolve(next());
		else if (arg === "--goshcoder") args.goshcoder = resolve(next());
		else if (arg === "--output") args.output = resolve(next());
		else if (arg === "--revision") args.revision = next();
		else if (arg === "--keep-unknown-fields") args.keepUnknown = true;
		else if (arg === "--rename") {
			const [from, to] = next().split("=");
			if (!from || !to) throw new Error("--rename takes from=to");
			args.rename[from] = to;
		} else throw new Error(`Unknown argument: ${arg}`);
	}
	if (!args.input || !args.goshcoder || !args.output) {
		throw new Error("Usage: --input models.all.json --goshcoder <repo> --output <dir>");
	}
	if (args.output.startsWith(`${args.goshcoder}/data`) || args.output === args.goshcoder) {
		throw new Error("Refusing to write into the repository's data directory");
	}
	return args;
}

const isRecord = (v) => typeof v === "object" && v !== null && !Array.isArray(v);
const stable = (v) =>
	Array.isArray(v)
		? `[${v.map(stable).join(",")}]`
		: isRecord(v)
			? `{${Object.keys(v)
					.sort()
					.map((k) => `${JSON.stringify(k)}:${stable(v[k])}`)
					.join(",")}}`
			: JSON.stringify(v);

function convert(piCatalog, args) {
	const out = {};
	const unknownFields = {};
	const skippedTypes = {};
	for (const piProvider of Object.keys(piCatalog).sort()) {
		const entries = piCatalog[piProvider];
		if (!Array.isArray(entries)) {
			throw new Error(`${piProvider}: expected the typed array catalog (models.all.json), got ${typeof entries}`);
		}
		const provider = args.rename[piProvider] ?? piProvider;
		const models = {};
		for (const entry of [...entries].sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0))) {
			const type = entry.type ?? "chat";
			if (type !== "chat") {
				skippedTypes[`${piProvider}/${type}`] = (skippedTypes[`${piProvider}/${type}`] ?? 0) + 1;
				continue;
			}
			if (models[entry.id]) throw new Error(`${piProvider}/${entry.id}: duplicate chat entry`);
			const model = {};
			for (const [key, value] of Object.entries(entry)) {
				if (KNOWN_FIELDS.includes(key)) model[key] = value;
				else {
					unknownFields[key] = (unknownFields[key] ?? 0) + 1;
					if (args.keepUnknown && key !== "type") model[key] = value;
				}
			}
			model.provider = provider;
			for (const required of ["id", "name", "api", "baseUrl", "reasoning", "contextWindow", "maxTokens"]) {
				if (model[required] === undefined) throw new Error(`${piProvider}/${entry.id}: missing ${required}`);
			}
			models[entry.id] = model;
		}
		if (Object.keys(models).length > 0) out[provider] = models;
	}
	return { catalog: out, unknownFields, skippedTypes };
}

function diff(oldCatalog, newCatalog) {
	const oldProviders = new Set(Object.keys(oldCatalog));
	const newProviders = new Set(Object.keys(newCatalog));
	const result = {
		providersAdded: [...newProviders].filter((p) => !oldProviders.has(p)).sort(),
		providersRemoved: [...oldProviders].filter((p) => !newProviders.has(p)).sort(),
		modelsAdded: [],
		modelsRemoved: [],
		modelsChanged: [],
		changedFieldCounts: {},
	};
	for (const provider of [...new Set([...oldProviders, ...newProviders])].sort()) {
		const before = oldCatalog[provider] ?? {};
		const after = newCatalog[provider] ?? {};
		for (const id of Object.keys(after)) {
			if (!(id in before)) {
				result.modelsAdded.push(`${provider}/${id}`);
				continue;
			}
			const fields = new Set([...Object.keys(before[id]), ...Object.keys(after[id])]);
			const changed = [...fields].filter((f) => stable(before[id][f]) !== stable(after[id][f])).sort();
			if (changed.length > 0) {
				result.modelsChanged.push({ model: `${provider}/${id}`, fields: changed });
				for (const f of changed) result.changedFieldCounts[f] = (result.changedFieldCounts[f] ?? 0) + 1;
			}
		}
		for (const id of Object.keys(before)) {
			if (!(id in after)) result.modelsRemoved.push(`${provider}/${id}`);
		}
	}
	return result;
}

function checkHandMaintained(newCatalog, extras, overrides) {
	const duplicateExtras = [];
	for (const [provider, models] of Object.entries(extras)) {
		for (const id of Object.keys(models)) {
			if (newCatalog[provider]?.[id]) duplicateExtras.push(`${provider}/${id}`);
		}
	}
	const missingOverrideTargets = [];
	const restatedOverrides = [];
	const liveOverrides = [];
	for (const [provider, models] of Object.entries(overrides)) {
		for (const [id, patch] of Object.entries(models)) {
			const model = newCatalog[provider]?.[id];
			if (!model) {
				missingOverrideTargets.push(`${provider}/${id}`);
				continue;
			}
			for (const [field, value] of Object.entries(patch)) {
				const entry = { target: `${provider}/${id}.${field}`, override: value, pi: model[field] };
				if (stable(model[field]) === stable(value)) restatedOverrides.push(entry);
				else liveOverrides.push(entry);
			}
		}
	}
	return { duplicateExtras, missingOverrideTargets, restatedOverrides, liveOverrides };
}

function main() {
	const args = parseArgs(process.argv.slice(2));
	const bytes = readFileSync(args.input);
	const digest = `sha256-${createHash("sha256").update(bytes).digest("hex")}`;
	if (args.revision && args.revision !== digest) {
		throw new Error(`Input does not match revision ${args.revision} (got ${digest})`);
	}
	const piCatalog = JSON.parse(bytes.toString("utf8"));
	if (!isRecord(piCatalog)) throw new Error("pi catalog must be an object");

	const { catalog, unknownFields, skippedTypes } = convert(piCatalog, args);
	const dataDir = join(args.goshcoder, "data");
	const current = JSON.parse(readFileSync(join(dataDir, "catalog.json"), "utf8"));
	const extras = JSON.parse(readFileSync(join(dataDir, "catalog_extra.json"), "utf8"));
	const overrides = JSON.parse(readFileSync(join(dataDir, "catalog_overrides.json"), "utf8"));

	const apis = {};
	const compatKeys = {};
	for (const models of Object.values(catalog)) {
		for (const model of Object.values(models)) {
			apis[model.api] = (apis[model.api] ?? 0) + 1;
			for (const key of Object.keys(model.compat ?? {})) compatKeys[key] = (compatKeys[key] ?? 0) + 1;
		}
	}
	const currentCompatKeys = new Set();
	for (const models of Object.values(current)) {
		for (const model of Object.values(models)) for (const key of Object.keys(model.compat ?? {})) currentCompatKeys.add(key);
	}

	const report = {
		inputRevision: digest,
		renamedProviders: args.rename,
		providers: Object.keys(catalog).length,
		models: Object.values(catalog).reduce((n, m) => n + Object.keys(m).length, 0),
		apis,
		unknownFieldsSeen: unknownFields,
		skippedNonChatModels: skippedTypes,
		newCompatKeys: Object.fromEntries(Object.entries(compatKeys).filter(([k]) => !currentCompatKeys.has(k))),
		allCompatKeys: compatKeys,
		diff: diff(current, catalog),
		handMaintained: checkHandMaintained(catalog, extras, overrides),
	};

	mkdirSync(args.output, { recursive: true });
	writeFileSync(join(args.output, "catalog.json"), JSON.stringify(catalog));
	writeFileSync(join(args.output, "report.json"), `${JSON.stringify(report, null, 2)}\n`);

	const d = report.diff;
	const h = report.handMaintained;
	console.log(`input ${digest}`);
	console.log(`providers ${report.providers}; chat models ${report.models}`);
	console.log(`providers added: ${d.providersAdded.join(", ") || "-"}; removed: ${d.providersRemoved.join(", ") || "-"}`);
	console.log(`models added ${d.modelsAdded.length}, removed ${d.modelsRemoved.length}, changed ${d.modelsChanged.length}`);
	console.log(`apis: ${JSON.stringify(apis)}`);
	console.log(`unknown fields: ${JSON.stringify(unknownFields)}`);
	console.log(`new compat keys: ${JSON.stringify(report.newCompatKeys)}`);
	console.log(`duplicate extras: ${h.duplicateExtras.join(", ") || "-"}`);
	console.log(`override targets missing: ${h.missingOverrideTargets.join(", ") || "-"}`);
	console.log(`overrides now restated by pi: ${h.restatedOverrides.map((o) => o.target).join(", ") || "-"}`);
	console.log(`overrides still differing: ${h.liveOverrides.map((o) => o.target).join(", ") || "-"}`);
}

main();
