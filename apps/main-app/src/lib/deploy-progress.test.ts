import { describe, expect, test } from 'bun:test'
import {
	createDeployProgress,
	createDeployStateReader,
	type DeploySnapshot,
	type DeployStateReader,
	type DeployTarget,
	resolveDeployEdges,
} from './deploy-progress'

const TOKEN = '3f2b1c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d'
const TARGET: DeployTarget = { did: 'did:plc:alice', rkey: 'blog', cid: `bafyrei${'a'.repeat(52)}` }
const RECORD_KEY = `changes:deploy:v1:record:did:plc:alice/blog/${TARGET.cid}`
const ACK_KEY = `changes:deploy:v1:ack:${TOKEN}`
const REVISION = 1_766_640_000_000

const UNAVAILABLE = { kind: 'unavailable' }
const OVERLOADED = { kind: 'overloaded' }

describe('resolveDeployEdges', () => {
	test('reads a comma-separated list, ignoring blanks and repeats', () => {
		expect(resolveDeployEdges('us-east, eu_west,us-east,')).toEqual(['us-east', 'eu_west'])
	})

	test('answers no edges rather than some of an invalid list', () => {
		for (const value of [undefined, '', ' , ', 'us-east,EU', 'us-east,-west', 'a'.repeat(33)]) {
			expect(resolveDeployEdges(value)).toEqual([])
		}
		const edges = Array.from({ length: 33 }, (_, index) => `edge-${index}`)
		expect(resolveDeployEdges(edges.join(','))).toEqual([])
		expect(resolveDeployEdges(edges.slice(1).join(','))).toHaveLength(32)
	})
})

describe('createDeployStateReader', () => {
	const read = (
		record: unknown,
		options: { acks?: string[] | Set<string>; current?: boolean; edges?: string[]; redis?: null } = {},
	) => {
		const commands: string[][] = []
		const databaseReads: string[][] = []
		const reader = createDeployStateReader({
			connectRedis: async () =>
				options.redis === null
					? null
					: {
							async send(command, args) {
								commands.push([command, ...args])
								if (command === 'SMEMBERS') return options.acks ?? []
								return record === null || typeof record === 'string' ? record : JSON.stringify(record)
							},
						},
			isSiteRecordCurrent: async (...args) => {
				databaseReads.push(args)
				return options.current ?? true
			},
			stream: 'changes',
			edges: options.edges ?? ['east', 'west'],
		})
		return { snapshot: reader(TARGET), commands, databaseReads }
	}
	const propagating = { status: 'propagating', revision: REVISION, token: TOKEN }

	test('waits at revision zero until the worker has written something', async () => {
		const { snapshot, commands, databaseReads } = read(null)
		expect(await snapshot).toEqual({ status: 'waiting', revision: 0 })
		expect(commands).toEqual([['GET', RECORD_KEY]])
		expect(databaseReads).toEqual([])
	})

	test('reports file progress without asking for acknowledgements', async () => {
		const { snapshot, commands } = read({
			status: 'processing',
			revision: REVISION,
			filesCompleted: 3,
			filesTotal: 9,
			token: null,
			reason: null,
		})
		expect(await snapshot).toEqual({
			status: 'processing',
			revision: REVISION * 64,
			filesCompleted: 3,
			filesTotal: 9,
			reason: undefined,
		})
		expect(commands).toHaveLength(1)
	})

	test('counts only configured edges and never shows the token', async () => {
		const { snapshot, commands, databaseReads } = read(propagating, { acks: ['west', 'stranger'] })
		const result = await snapshot
		expect(result).toMatchObject({
			status: 'propagating',
			revision: REVISION * 64 + 1,
			pendingEdges: ['east'],
		})
		expect(JSON.stringify(result)).not.toContain(TOKEN)
		expect(commands[1]).toEqual(['SMEMBERS', ACK_KEY])
		expect(databaseReads).toEqual([])
	})

	test('is live only once every edge acknowledged it and the primary still holds it', async () => {
		const acks = new Set(['east', 'west'])
		const live = read(propagating, { acks })
		expect(await live.snapshot).toMatchObject({ status: 'live', revision: REVISION * 64 + 2, pendingEdges: [] })
		expect(live.databaseReads).toEqual([[TARGET.did, TARGET.rkey, TARGET.cid]])

		const replaced = read(propagating, { acks, current: false })
		expect(await replaced.snapshot).toMatchObject({ status: 'propagating', pendingEdges: [] })
	})

	test('passes on a reason only when it is a plain code', async () => {
		const reason = (value: string) => read({ status: 'rejected', revision: REVISION, reason: value }).snapshot
		expect(await reason('too_many_files')).toMatchObject({ status: 'rejected', reason: 'too_many_files' })
		expect((await reason('GET https://internal.example failed')).reason).toBeUndefined()
	})

	test('refuses to guess without configured edges or Redis', async () => {
		const unconfigured = read(propagating, { edges: [] })
		await expect(unconfigured.snapshot).rejects.toMatchObject(UNAVAILABLE)
		expect(unconfigured.commands).toEqual([])
		await expect(read(propagating, { redis: null }).snapshot).rejects.toMatchObject(UNAVAILABLE)
	})

	test.each([
		'not json',
		'null',
		{ status: 'live', revision: REVISION },
		{ status: 'processing', revision: -1 },
		{ status: 'processing', revision: Number.MAX_SAFE_INTEGER },
		{ status: 'processing', revision: REVISION, filesTotal: '9' },
		{ status: 'propagating', revision: REVISION },
		{ status: 'propagating', revision: REVISION, token: '*' },
	])('rejects a record it does not understand: %j', async (record) => {
		await expect(read(record).snapshot).rejects.toThrow()
	})
})

describe('createDeployProgress', () => {
	const FAST = { waitMs: 120, pollIntervalMs: 10, readTimeoutMs: 60 }
	const processing = (revision: number): DeploySnapshot => ({ status: 'processing', revision })
	const never = () => new Promise<never>(() => {})
	/** A reader that answers each snapshot once, then keeps answering the last. */
	const sequence = (...snapshots: DeploySnapshot[]) => {
		const state = { reads: 0 }
		const reader: DeployStateReader = async () => snapshots[Math.min(state.reads++, snapshots.length - 1)]!
		return { reader, state }
	}

	test('answers a first call, or one that is behind, without waiting', async () => {
		const { reader, state } = sequence(processing(5))
		const progress = createDeployProgress(reader, { ...FAST, waitMs: 60_000 })
		expect(await progress.read(TARGET)).toEqual(processing(5))
		expect(await progress.read(TARGET, { after: 4 })).toEqual(processing(5))
		// A record that expired or was rewritten can also be older than the caller's.
		expect(await progress.read(TARGET, { after: 9 })).toEqual(processing(5))
		expect(state.reads).toBe(3)
	})

	test('waits for the revision to change', async () => {
		const { reader, state } = sequence(processing(5), processing(5), processing(6))
		const progress = createDeployProgress(reader, { ...FAST, waitMs: 60_000 })
		expect(await progress.read(TARGET, { after: 5 })).toEqual(processing(6))
		expect(state.reads).toBe(3)
	})

	test('answers an unchanged snapshot when the wait ends', async () => {
		const { reader } = sequence(processing(5))
		const started = performance.now()
		expect(await createDeployProgress(reader, FAST).read(TARGET, { after: 5 })).toEqual(processing(5))
		expect(performance.now() - started).toBeGreaterThanOrEqual(FAST.waitMs - 5)
	})

	test('does not wait on a finished deploy', async () => {
		for (const status of ['live', 'rejected', 'superseded'] as const) {
			const { reader } = sequence({ status, revision: 5 })
			const progress = createDeployProgress(reader, { ...FAST, waitMs: 60_000 })
			expect(await progress.read(TARGET, { after: 5 })).toEqual({ status, revision: 5 })
		}
	})

	test('sees a deploy turn live at the revision the caller already has', async () => {
		const { reader } = sequence({ status: 'propagating', revision: 7 }, { status: 'live', revision: 7 })
		const progress = createDeployProgress(reader, { ...FAST, waitMs: 60_000 })
		expect(await progress.read(TARGET, { after: 7 })).toEqual({ status: 'live', revision: 7 })
	})

	test('reads once per interval for every caller waiting on the same version', async () => {
		const { reader, state } = sequence(processing(5))
		const progress = createDeployProgress(reader, { ...FAST, pollIntervalMs: 50 })
		await Promise.all(Array.from({ length: 8 }, () => progress.read(TARGET, { after: 5 })))
		// One at the start, one per interval, and one as the wait ends.
		expect(state.reads).toBeLessThanOrEqual(4)
	})

	test('stops waiting when the caller disconnects', async () => {
		const { reader, state } = sequence(processing(5))
		const controller = new AbortController()
		const progress = createDeployProgress(reader, { ...FAST, waitMs: 60_000, maxCallsPerAccount: 1 })
		const waiting = progress.read(TARGET, { after: 5, signal: controller.signal })
		await Bun.sleep(25)
		controller.abort()
		await waiting
		const reads = state.reads
		await Bun.sleep(40)
		expect(state.reads).toBe(reads)
		// Its place is free again.
		expect(await progress.read(TARGET)).toEqual(processing(5))
	})

	test('hides why a read failed, and recovers on the next call', async () => {
		let failing = true
		const progress = createDeployProgress(async () => {
			if (failing) throw new Error('redis://user:secret@cache.internal refused')
			return processing(5)
		}, FAST)
		await expect(progress.read(TARGET)).rejects.toMatchObject({
			...UNAVAILABLE,
			message: 'deploy progress is unavailable right now',
		})
		failing = false
		expect(await progress.read(TARGET)).toEqual(processing(5))
	})

	test('a stalled read times out, is not repeated, and holds its place', async () => {
		let reads = 0
		const progress = createDeployProgress(
			() => {
				reads++
				return never()
			},
			{ ...FAST, maxTargets: 1 },
		)
		await expect(progress.read(TARGET)).rejects.toMatchObject(UNAVAILABLE)
		await expect(progress.read(TARGET)).rejects.toMatchObject(UNAVAILABLE)
		expect(reads).toBe(1)
		await expect(progress.read({ ...TARGET, rkey: 'docs' })).rejects.toMatchObject(OVERLOADED)
	})

	test('limits the calls in flight for one account and in total', async () => {
		const { reader } = sequence(processing(5))
		const progress = createDeployProgress(reader, { ...FAST, maxCalls: 3, maxCallsPerAccount: 2 })
		const wait = (did: string) => progress.read({ ...TARGET, did }, { after: 5 })
		const waiting = [wait('did:plc:alice'), wait('did:plc:alice'), wait('did:plc:bob')]
		await expect(wait('did:plc:alice')).rejects.toMatchObject(OVERLOADED)
		await expect(wait('did:plc:carol')).rejects.toMatchObject(OVERLOADED)
		await Promise.all(waiting)
		expect(await progress.read({ ...TARGET, did: 'did:plc:carol' })).toEqual(processing(5))
	})

	test('limits how many calls one account starts per minute', async () => {
		const { reader } = sequence(processing(5))
		const progress = createDeployProgress(reader, { ...FAST, maxCallsPerMinute: 2 })
		await progress.read(TARGET)
		await progress.read(TARGET)
		await expect(progress.read(TARGET)).rejects.toMatchObject(OVERLOADED)
		expect(await progress.read({ ...TARGET, did: 'did:plc:bob' })).toEqual(processing(5))
	})
})
