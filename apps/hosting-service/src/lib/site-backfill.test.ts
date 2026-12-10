import { afterAll, afterEach, beforeAll, describe, expect, setSystemTime, test } from 'bun:test'
import {
	createSiteBackfill,
	DEFAULT_SITE_BACKFILL_CONFIG,
	lookupSiteRecordOnPds,
	resolveSiteBackfillConfig,
	type SiteRecordState,
} from './site-backfill'
import {
	OWNER_DID as DID,
	type FakePds,
	recordNotFound,
	siteRecord,
	startFakePds,
	UNKNOWN_DID,
} from './site-backfill.fixture'

let pds: FakePds
beforeAll(() => {
	pds = startFakePds()
})
afterAll(() => pds.stop())

const lookup = (did: string, rkey: string) => lookupSiteRecordOnPds(did, rkey, AbortSignal.timeout(5_000))

describe('lookupSiteRecordOnPds', () => {
	test('finds a valid record on the PDS the DID document names', async () => {
		pds.respond = () =>
			Response.json({ uri: `at://${DID}/place.wisp.fs/pr-869a409`, cid: 'bafyrei-record', value: siteRecord() })
		expect(await lookup(DID, 'pr-869a409')).toBe('present')
	})

	test('accepts nodes that carry `type` without `$type`, like the firehose', async () => {
		const entry = siteRecord().root.entries[0]
		const untyped = {
			...siteRecord(),
			root: { type: 'directory', entries: [{ ...entry, node: { ...entry?.node, $type: undefined } }] },
		}
		pds.respond = () => Response.json({ cid: 'bafyrei-record', value: untyped })
		expect(await lookup(DID, 'pr-869a409')).toBe('present')
	})

	test.each([
		['RecordNotFound', recordNotFound],
		['RepoTakendown', () => Response.json({ error: 'RepoTakendown' }, { status: 400 })],
		['a gateway 404', () => new Response('gone', { status: 404 })],
		['an invalid record', () => Response.json({ cid: 'bafyrei-record', value: { $type: 'place.wisp.fs', site: 1 } })],
		['a record without a cid', () => Response.json({ value: siteRecord() })],
	])('%s is absent', async (_name, respond) => {
		pds.respond = respond
		expect(await lookup(DID, 'nope')).toBe('absent')
	})

	test.each([
		['a 500', () => new Response('oops', { status: 500 })],
		['a 429', () => new Response('slow down', { status: 429 })],
		['a body that is not JSON', () => new Response('<html>proxy</html>', { status: 200 })],
	])('%s is unknown', async (_name, respond) => {
		pds.respond = respond
		expect(await lookup(DID, 'pr-869a409')).toBe('unknown')
	})

	test('a DID the PLC directory never saw is absent without asking any PDS', async () => {
		pds.asked.length = 0
		expect(await lookup(UNKNOWN_DID, 'pr-869a409')).toBe('absent')
		expect(pds.asked).toEqual([])
	})
})

describe('createSiteBackfill', () => {
	afterEach(() => setSystemTime())

	function backfill(answers: SiteRecordState | (() => Promise<SiteRecordState>), overrides = {}) {
		const probes: string[] = []
		const takenDown = new Set<string>()
		const instance = createSiteBackfill({
			...DEFAULT_SITE_BACKFILL_CONFIG,
			...overrides,
			lookup: async (did, rkey) => {
				probes.push(`${did}/${rkey}`)
				return typeof answers === 'function' ? await answers() : answers
			},
			isTakenDown: (did, rkey) => takenDown.has(did) || takenDown.has(`${did}/${rkey}`),
		})
		return { instance, probes, takenDown }
	}

	test('remembers a missing site for the absent TTL, then asks again', async () => {
		setSystemTime(new Date('2026-12-10T00:00:00Z'))
		const { instance, probes } = backfill('absent', { absentTtlMs: 60_000 })

		expect(await instance.check(DID, 'gone')).toBe('absent')
		expect(instance.known(DID, 'gone')).toBe('absent')
		expect(await instance.check(DID, 'gone')).toBe('absent')
		expect(probes).toHaveLength(1)

		setSystemTime(new Date('2026-12-10T00:01:01Z'))
		expect(instance.known(DID, 'gone')).toBeUndefined()
		expect(await instance.check(DID, 'gone')).toBe('absent')
		expect(probes).toHaveLength(2)
	})

	test('does not remember an unknown answer', async () => {
		const { instance, probes } = backfill('unknown')
		expect(await instance.check(DID, 'flaky')).toBe('unknown')
		expect(instance.known(DID, 'flaky')).toBeUndefined()
		expect(await instance.check(DID, 'flaky')).toBe('unknown')
		expect(probes).toHaveLength(2)
	})

	test('a burst of requests for one site makes one probe', async () => {
		let release!: () => void
		const gate = new Promise<void>((resolve) => {
			release = resolve
		})
		const { instance, probes } = backfill(async () => {
			await gate
			return 'present'
		})
		const answers = Array.from({ length: 20 }, () => instance.check(DID, 'pr-869a409'))
		release()
		expect(await Promise.all(answers)).toEqual(Array(20).fill('present'))
		expect(probes).toHaveLength(1)
	})

	test('a slow PDS is cut off at the timeout and counted as unknown', async () => {
		const { instance } = createSlowBackfill()
		const startedAt = performance.now()
		expect(await instance.check(DID, 'slow')).toBe('unknown')
		expect(performance.now() - startedAt).toBeLessThan(1_000)
	})

	function createSlowBackfill() {
		const instance = createSiteBackfill({
			...DEFAULT_SITE_BACKFILL_CONFIG,
			timeoutMs: 50,
			lookup: (_did, _rkey, signal) =>
				new Promise((_resolve, reject) => signal.addEventListener('abort', () => reject(signal.reason))),
			isTakenDown: () => false,
		})
		return { instance }
	}

	test('limits probes per account, without spending other accounts', async () => {
		const { instance, probes } = backfill('present', {
			perAccount: { burst: 2, refillPerMinute: 1, maxClients: 100 },
		})
		expect(await instance.check(DID, 'a')).toBe('present')
		expect(await instance.check(DID, 'b')).toBe('present')
		expect(await instance.check(DID, 'c')).toBe('unknown')
		expect(await instance.check(UNKNOWN_DID, 'a')).toBe('present')
		expect(probes).toEqual([`${DID}/a`, `${DID}/b`, `${UNKNOWN_DID}/a`])
	})

	test('limits probes per edge across accounts', async () => {
		const { instance, probes } = backfill('absent', { perEdge: { burst: 3, refillPerMinute: 1 } })
		const states = []
		for (let i = 0; i < 5; i++) states.push(await instance.check(`did:plc:${String(i).repeat(24)}`, 'site'))
		expect(states).toEqual(['absent', 'absent', 'absent', 'unknown', 'unknown'])
		expect(probes).toHaveLength(3)
	})

	test('never probes a taken-down site or account', async () => {
		const { instance, probes, takenDown } = backfill('present')
		takenDown.add(`${DID}/shop`)
		takenDown.add(UNKNOWN_DID)
		expect(await instance.check(DID, 'shop')).toBe('absent')
		expect(await instance.check(UNKNOWN_DID, 'anything')).toBe('absent')
		expect(probes).toEqual([])
	})
})

describe('resolveSiteBackfillConfig', () => {
	test('is on by default and can be turned off', () => {
		expect(resolveSiteBackfillConfig({})).toEqual(DEFAULT_SITE_BACKFILL_CONFIG)
		expect(resolveSiteBackfillConfig({ WISP_BACKFILL_ON_ACCESS: 'off' })).toBeNull()
	})

	test('takes a timeout and absent TTL within bounds', () => {
		const config = resolveSiteBackfillConfig({
			WISP_BACKFILL_TIMEOUT_MS: '1000',
			WISP_BACKFILL_ABSENT_TTL_SECONDS: '30',
		})
		expect(config?.timeoutMs).toBe(1_000)
		expect(config?.absentTtlMs).toBe(30_000)
		expect(resolveSiteBackfillConfig({ WISP_BACKFILL_TIMEOUT_MS: '0' })?.timeoutMs).toBe(2_500)
	})
})
