import { describe, expect, test } from 'bun:test'
import path from 'node:path'
import { WISP_PERMISSION_SETS } from '../packages/@wispplace/constants/src/oauth-scopes'
import {
	diffJson,
	fetchPublished,
	LEXICON_COLLECTION,
	LEXICON_REPO_DID,
	type PlannedRecord,
	permissionSetRecord,
	planPublish,
	publish,
	resolvePds,
	staleFiles,
} from './publish-permission-sets'

const NSID = 'place.wisp.authHosting'
const SET = WISP_PERMISSION_SETS[NSID]!
const PDS = 'https://pds.example.com'

/** The set as it was before a method was added to it. */
const withoutLastMethod = () => {
	const record = structuredClone(permissionSetRecord(NSID, SET))
	const rpc = record.defs.main.permissions.find((permission) => permission.resource === 'rpc') as { lxm: string[] }
	const removed = rpc.lxm.pop()!
	return { record, removed, previous: rpc.lxm[rpc.lxm.length - 1]! }
}

/** The same value with every object's keys in reverse order. */
const reversedKeys = (value: unknown): unknown =>
	Array.isArray(value)
		? value.map(reversedKeys)
		: value && typeof value === 'object'
			? Object.fromEntries(
					Object.entries(value)
						.reverse()
						.map(([key, inner]) => [key, reversedKeys(inner)]),
				)
			: value

/** A fetch that answers from a list of handlers in order and records every request. */
const scripted = (...answers: Array<(url: string, init?: RequestInit) => Response>) => {
	const requests: Array<{ url: string; init?: RequestInit }> = []
	const fetch = async (url: string, init?: RequestInit) => {
		requests.push({ url, init })
		const answer = answers.shift()
		if (!answer) throw new Error(`unexpected request to ${url}`)
		return answer(url, init)
	}
	return { fetch, requests }
}

describe('diffJson', () => {
	test('is empty for values that differ only in key order', () => {
		expect(diffJson({ b: 1, a: [1, { y: 2, x: 1 }] }, { a: [1, { x: 1, y: 2 }], b: 1 })).toEqual([])
	})

	test('shows an added method, with context, and elides the rest', () => {
		const { record, removed, previous } = withoutLastMethod()
		const diff = diffJson(record, permissionSetRecord(NSID, SET), 1)
		// The line before it gains a comma, as in any JSON line diff.
		expect(
			diff.filter((line) => line.startsWith('+') || line.startsWith('-')).map((line) => line.replace(/\s+/g, ' ')),
		).toEqual([`- "${previous}"`, `+ "${previous}",`, `+ "${removed}"`])
		expect(diff).toContain('  …')
		expect(diff.length).toBeLessThan(10)
	})

	test('shows everything as added when nothing is published', () => {
		const diff = diffJson(undefined, { a: 1 })
		expect(diff).toEqual(['+ {', '+   "a": 1', '+ }'])
	})
})

describe('planPublish', () => {
	test('creates what is missing, updates what changed, and skips what is the same', () => {
		const { record: older } = withoutLastMethod()
		const sites = permissionSetRecord('place.wisp.authSites', WISP_PERMISSION_SETS['place.wisp.authSites']!)
		const plan = planPublish(WISP_PERMISSION_SETS, {
			'place.wisp.authSites': {
				cid: 'bafysites',
				value: reversedKeys(sites),
			},
			[NSID]: { cid: 'bafyhosting', value: older },
			'place.wisp.authWebhooks': null,
		})
		const byNsid = Object.fromEntries(plan.map((entry) => [entry.nsid, entry]))
		expect(byNsid['place.wisp.authSites']).toMatchObject({ action: 'unchanged', diff: [] })
		expect(byNsid[NSID]).toMatchObject({ action: 'update', swapRecord: 'bafyhosting' })
		expect(byNsid['place.wisp.authWebhooks']).toMatchObject({ action: 'create', swapRecord: null })
		// Not listed at all reads as not published.
		expect(byNsid['place.wisp.authFullAccess']).toMatchObject({ action: 'create', swapRecord: null })
		expect(byNsid[NSID]!.record).toEqual({ $type: LEXICON_COLLECTION, lexicon: 1, id: NSID, defs: { main: SET } })
	})
})

describe('lexicons/permissions', () => {
	test('holds exactly the sets defined in code', async () => {
		expect(await staleFiles(path.resolve(import.meta.dir, '../lexicons/permissions'), WISP_PERMISSION_SETS)).toEqual([])
	})
})

describe('reading what is published', () => {
	test('finds the PDS in the PLC document', async () => {
		const { fetch, requests } = scripted(() =>
			Response.json({
				service: [{ id: '#atproto_pds', type: 'AtprotoPersonalDataServer', serviceEndpoint: `${PDS}/` }],
			}),
		)
		expect(await resolvePds(LEXICON_REPO_DID, 'https://plc.example/', fetch)).toBe(PDS)
		expect(requests[0]!.url).toBe(`https://plc.example/${LEXICON_REPO_DID}`)
	})

	test('a missing record is null, a found one carries its CID, any other refusal throws', async () => {
		const { fetch, requests } = scripted(
			() => Response.json({ error: 'RecordNotFound', message: 'Could not locate record' }, { status: 400 }),
			() => Response.json({ uri: 'at://…', cid: 'bafyfound', value: { id: NSID } }),
			() => Response.json({ error: 'InvalidRequest' }, { status: 400 }),
		)
		expect(await fetchPublished(PDS, NSID, fetch)).toBeNull()
		expect(await fetchPublished(PDS, NSID, fetch)).toEqual({ cid: 'bafyfound', value: { id: NSID } })
		await expect(fetchPublished(PDS, NSID, fetch)).rejects.toThrow('InvalidRequest')
		const url = new URL(requests[0]!.url)
		expect(url.pathname).toBe('/xrpc/com.atproto.repo.getRecord')
		expect(Object.fromEntries(url.searchParams)).toEqual({
			repo: LEXICON_REPO_DID,
			collection: LEXICON_COLLECTION,
			rkey: NSID,
		})
	})
})

describe('publish', () => {
	const entry = (action: PlannedRecord['action'], swapRecord: string | null): PlannedRecord => ({
		nsid: NSID,
		action,
		record: permissionSetRecord(NSID, SET),
		swapRecord,
		diff: [],
	})

	test('signs in only when something changed', async () => {
		const { fetch, requests } = scripted()
		expect(await publish(PDS, 'app-password', [entry('unchanged', 'bafy')], fetch)).toEqual([])
		expect(requests).toEqual([])
	})

	test('puts each changed record over the CID it was compared against', async () => {
		const { fetch, requests } = scripted(
			() => Response.json({ did: LEXICON_REPO_DID, accessJwt: 'access' }),
			() => Response.json({ uri: 'at://…', cid: 'bafynew' }),
		)
		expect(await publish(PDS, 'app-password', [entry('update', 'bafyold')], fetch)).toEqual([NSID])
		expect(JSON.parse(String(requests[0]!.init?.body))).toEqual({
			identifier: LEXICON_REPO_DID,
			password: 'app-password',
		})
		expect(requests[1]!.url).toBe(`${PDS}/xrpc/com.atproto.repo.putRecord`)
		expect(new Headers(requests[1]!.init?.headers).get('authorization')).toBe('Bearer access')
		expect(JSON.parse(String(requests[1]!.init?.body))).toEqual({
			repo: LEXICON_REPO_DID,
			collection: LEXICON_COLLECTION,
			rkey: NSID,
			record: permissionSetRecord(NSID, SET),
			swapRecord: 'bafyold',
		})
	})

	test('a refused put stops the run', async () => {
		const { fetch } = scripted(
			() => Response.json({ did: LEXICON_REPO_DID, accessJwt: 'access' }),
			() => Response.json({ error: 'InvalidSwap', message: 'Record was at bafyother' }, { status: 400 }),
		)
		await expect(publish(PDS, 'app-password', [entry('update', 'bafyold')], fetch)).rejects.toThrow('InvalidSwap')
	})

	test('the password is not sent to a server reached in the clear', async () => {
		const { fetch, requests } = scripted()
		for (const pds of ['http://pds.example.com', 'http://localhost.evil.example', 'ftp://pds.example.com']) {
			await expect(publish(pds, 'app-password', [entry('create', null)], fetch)).rejects.toThrow('not https')
		}
		expect(requests).toEqual([])
	})

	test('never writes as another account', async () => {
		const { fetch, requests } = scripted(() => Response.json({ did: 'did:plc:someoneelse', accessJwt: 'access' }))
		await expect(publish(PDS, 'app-password', [entry('create', null)], fetch)).rejects.toThrow('did:plc:someoneelse')
		expect(requests).toHaveLength(1)
	})
})
