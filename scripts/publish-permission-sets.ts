#!/usr/bin/env bun
/**
 * Publishes wisp's OAuth permission sets as `com.atproto.lexicon.schema` records in the repo
 * `_lexicon.wisp.place` names, so authorization servers can resolve `include:place.wisp.auth*`.
 * The sets themselves live in packages/@wispplace/constants/src/oauth-scopes.ts.
 *
 *   bun run publish:permission-sets            dry run: what differs locally and from what is published
 *   bun run publish:permission-sets --write    regenerate lexicons/permissions/*.json
 *   WISP_PUBLISH_APP_PASSWORD=… bun run publish:permission-sets --publish
 *
 * Nothing is written to a repo without `--publish`. Each record is put with `swapRecord` set to
 * the CID the dry run compared against, so a record changed since then is refused, not overwritten.
 */
import { readFile, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { type LexiconPermissionSet, WISP_PERMISSION_SETS } from '../packages/@wispplace/constants/src/oauth-scopes'

/** The repo `_lexicon.wisp.place` points at. */
export const LEXICON_REPO_DID = 'did:plc:7puq73yz2hkvbcpdhnsze2qw'
export const LEXICON_COLLECTION = 'com.atproto.lexicon.schema'

/** The file each set is kept in under lexicons/permissions. */
export const PERMISSION_SET_FILES: Record<string, string> = {
	'place.wisp.authSites': 'auth-sites.json',
	'place.wisp.authWebhooks': 'auth-webhooks.json',
	'place.wisp.authHosting': 'auth-hosting.json',
	'place.wisp.authFullAccess': 'auth-full-access.json',
}

export interface LexiconDocument {
	lexicon: 1
	id: string
	defs: { main: LexiconPermissionSet }
}

/** The lexicon document for one set, as kept in lexicons/permissions. */
export const permissionSetDocument = (nsid: string, set: LexiconPermissionSet): LexiconDocument => ({
	lexicon: 1,
	id: nsid,
	defs: { main: set },
})

/** The record published for one set: the document, typed. */
export const permissionSetRecord = (nsid: string, set: LexiconPermissionSet) => ({
	$type: LEXICON_COLLECTION,
	...permissionSetDocument(nsid, set),
})

/** JSON with object keys sorted, so two values compare and diff by meaning, not key order. */
export const canonicalJson = (value: unknown): string =>
	JSON.stringify(
		value,
		(_key, inner) =>
			inner && typeof inner === 'object' && !Array.isArray(inner)
				? Object.fromEntries(Object.entries(inner).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)))
				: inner,
		2,
	)

/**
 * A line diff of two values' canonical JSON: `-` lines only in `before`, `+` lines only in `after`,
 * unchanged lines kept only within `context` lines of a change. Empty when they mean the same.
 */
export const diffJson = (before: unknown, after: unknown, context = 2): string[] => {
	const a = before === undefined ? [] : canonicalJson(before).split('\n')
	const b = canonicalJson(after).split('\n')
	// Longest common subsequence, from the end, so the walk below goes forward.
	const lcs = Array.from({ length: a.length + 1 }, () => new Array<number>(b.length + 1).fill(0))
	for (let i = a.length - 1; i >= 0; i--) {
		for (let j = b.length - 1; j >= 0; j--) {
			lcs[i]![j] = a[i] === b[j] ? lcs[i + 1]![j + 1]! + 1 : Math.max(lcs[i + 1]![j]!, lcs[i]![j + 1]!)
		}
	}
	const lines: Array<{ mark: ' ' | '-' | '+'; text: string }> = []
	let i = 0
	let j = 0
	while (i < a.length || j < b.length) {
		if (i < a.length && j < b.length && a[i] === b[j]) {
			lines.push({ mark: ' ', text: a[i++]! })
			j++
		} else if (i < a.length && (j === b.length || lcs[i + 1]![j]! >= lcs[i]![j + 1]!)) {
			lines.push({ mark: '-', text: a[i++]! })
		} else {
			lines.push({ mark: '+', text: b[j++]! })
		}
	}
	const changed = lines.flatMap((line, index) => (line.mark === ' ' ? [] : [index]))
	if (changed.length === 0) return []
	const near = (index: number) => changed.some((at) => Math.abs(at - index) <= context)
	const out: string[] = []
	lines.forEach((line, index) => {
		if (near(index)) out.push(`${line.mark} ${line.text}`)
		else if (out[out.length - 1] !== '  …') out.push('  …')
	})
	return out
}

export interface PublishedRecord {
	cid: string
	value: unknown
}

/** Where records are published: a repo, and one collection in it. */
export interface RecordHome {
	repo: string
	collection: string
}

const LEXICONS: RecordHome = { repo: LEXICON_REPO_DID, collection: LEXICON_COLLECTION }

export interface PlannedRecord {
	/** The record key. */
	nsid: string
	action: 'create' | 'update' | 'unchanged'
	record: object
	/** What the put must replace: the published CID, or null where nothing is published yet. */
	swapRecord: string | null
	diff: string[]
}

/** What publishing would do for each set, given what is published (null: no record). */
export const planPublish = (
	sets: Record<string, LexiconPermissionSet>,
	published: Record<string, PublishedRecord | null>,
): PlannedRecord[] =>
	Object.entries(sets).map(([nsid, set]) => {
		const record = permissionSetRecord(nsid, set)
		const current = published[nsid] ?? null
		const diff = diffJson(current?.value, record)
		return {
			nsid,
			action: current === null ? 'create' : diff.length === 0 ? 'unchanged' : 'update',
			record,
			swapRecord: current?.cid ?? null,
			diff,
		}
	})

type Fetch = (input: string, init?: RequestInit) => Promise<Response>

const json = async (response: Response, what: string): Promise<Record<string, unknown>> => {
	const body = (await response.json().catch(() => null)) as Record<string, unknown> | null
	if (!response.ok || body === null) {
		throw new Error(`${what} failed: ${response.status} ${body ? JSON.stringify(body) : ''}`.trim())
	}
	return body
}

/** The PDS hosting `did`, from its PLC document. */
export const resolvePds = async (did: string, plcDirectory: string, fetch: Fetch): Promise<string> => {
	const document = await json(await fetch(`${plcDirectory.replace(/\/+$/, '')}/${did}`), `resolving ${did}`)
	const services = Array.isArray(document.service) ? (document.service as Array<Record<string, unknown>>) : []
	const pds = services.find((service) => service.id === '#atproto_pds')?.serviceEndpoint
	if (typeof pds !== 'string') throw new Error(`${did} names no PDS`)
	return pds.replace(/\/+$/, '')
}

/** The published record for `nsid`, or null when there is none. */
export const fetchPublished = async (
	pds: string,
	nsid: string,
	fetch: Fetch,
	home = LEXICONS,
): Promise<PublishedRecord | null> => {
	const query = new URLSearchParams({ ...home, rkey: nsid })
	const response = await fetch(`${pds}/xrpc/com.atproto.repo.getRecord?${query}`)
	if (response.status === 400 || response.status === 404) {
		const body = (await response.json().catch(() => null)) as { error?: string } | null
		if (body?.error === 'RecordNotFound') return null
		throw new Error(`reading ${nsid} failed: ${response.status} ${JSON.stringify(body)}`)
	}
	const body = await json(response, `reading ${nsid}`)
	return { cid: String(body.cid), value: body.value }
}

/** Puts every changed record, each only over the CID it was compared against. */
export const publish = async (
	pds: string,
	password: string,
	plan: readonly PlannedRecord[],
	fetch: Fetch,
	home = LEXICONS,
): Promise<string[]> => {
	const changed = plan.filter((entry) => entry.action !== 'unchanged')
	if (changed.length === 0) return []
	// The PDS address comes from a directory lookup; the password is not sent in the clear on its say-so.
	if (!/^https:\/\/|^http:\/\/(?:localhost|127\.0\.0\.1)(?::\d+)?$/.test(pds)) {
		throw new Error(`refusing to sign in to ${pds}: not https`)
	}
	const session = await json(
		await fetch(`${pds}/xrpc/com.atproto.server.createSession`, {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ identifier: home.repo, password }),
		}),
		'signing in',
	)
	if (session.did !== home.repo) throw new Error(`signed in as ${session.did}, not ${home.repo}`)
	const written: string[] = []
	for (const entry of changed) {
		await json(
			await fetch(`${pds}/xrpc/com.atproto.repo.putRecord`, {
				method: 'POST',
				headers: { 'content-type': 'application/json', authorization: `Bearer ${session.accessJwt}` },
				body: JSON.stringify({
					...home,
					rkey: entry.nsid,
					record: entry.record,
					swapRecord: entry.swapRecord,
				}),
			}),
			`publishing ${entry.nsid}`,
		)
		written.push(entry.nsid)
	}
	return written
}

/** Sets whose file under lexicons/permissions does not hold the document defined in code. */
export const staleFiles = async (
	directory: string,
	sets: Record<string, LexiconPermissionSet>,
): Promise<Array<{ nsid: string; file: string; diff: string[] }>> => {
	const stale = []
	for (const [nsid, set] of Object.entries(sets)) {
		const file = path.join(directory, PERMISSION_SET_FILES[nsid] ?? `${nsid}.json`)
		const onDisk = await readFile(file, 'utf8').then(JSON.parse, () => undefined)
		const diff = diffJson(onDisk, permissionSetDocument(nsid, set))
		if (diff.length > 0) stale.push({ nsid, file, diff })
	}
	return stale
}

const main = async () => {
	const args = new Set(process.argv.slice(2))
	const unknown = [...args].filter((arg) => arg !== '--write' && arg !== '--publish')
	if (unknown.length > 0) throw new Error(`unknown argument: ${unknown.join(' ')}`)
	const directory = path.resolve(import.meta.dir, '../lexicons/permissions')

	if (args.has('--write')) {
		for (const [nsid, set] of Object.entries(WISP_PERMISSION_SETS)) {
			const file = path.join(directory, PERMISSION_SET_FILES[nsid] ?? `${nsid}.json`)
			await writeFile(file, `${JSON.stringify(permissionSetDocument(nsid, set), null, 2)}\n`)
		}
		console.log(`wrote ${Object.keys(WISP_PERMISSION_SETS).length} files to ${path.relative(process.cwd(), directory)}`)
	}

	const stale = await staleFiles(directory, WISP_PERMISSION_SETS)
	for (const { file, diff } of stale)
		console.log(`\n${path.relative(process.cwd(), file)} is out of date:\n${diff.join('\n')}`)

	const plcDirectory = process.env.WISP_PLC_DIRECTORY_URL || 'https://plc.directory'
	const pds = await resolvePds(LEXICON_REPO_DID, plcDirectory, fetch)
	const published = Object.fromEntries(
		await Promise.all(
			Object.keys(WISP_PERMISSION_SETS).map(async (nsid) => [nsid, await fetchPublished(pds, nsid, fetch)] as const),
		),
	)
	const plan = planPublish(WISP_PERMISSION_SETS, published)
	console.log(`\npublished in ${LEXICON_REPO_DID} at ${pds}:`)
	for (const entry of plan) {
		console.log(`\n${entry.nsid}: ${entry.action}`)
		if (entry.diff.length > 0 && entry.action === 'update') console.log(entry.diff.join('\n'))
	}

	if (!args.has('--publish')) {
		console.log('\ndry run: nothing published. Pass --publish to write the records.')
		return
	}
	// What is published should be what git holds, so a stale file stops the publish.
	if (stale.length > 0) throw new Error('lexicons/permissions is out of date; run with --write first and commit it')
	const password = process.env.WISP_PUBLISH_APP_PASSWORD
	if (!password) throw new Error(`WISP_PUBLISH_APP_PASSWORD must hold an app password for ${LEXICON_REPO_DID}`)
	const written = await publish(pds, password, plan, fetch)
	console.log(written.length > 0 ? `\npublished ${written.join(', ')}` : '\nnothing to publish')
}

if (import.meta.main) {
	main().catch((error: unknown) => {
		console.error(error instanceof Error ? error.message : error)
		process.exit(1)
	})
}
