import { describe, expect, test } from 'bun:test'
import type { Did } from '@atcute/lexicons'
import { clientsFor } from '../api/clients'
import { followRollout, type Rollout, type RolloutTiming, type WrittenManifest } from './rollout'
import { ANA, createWorld, NEKO } from './test-world'

const TIMING: RolloutTiming = { deadline: 2000, request: 1000, pace: 1, backoff: 1, maxBackoff: 4 }

const manifestOf = (did: Did, cid = 'bafyreiana'): WrittenManifest => ({
	did,
	uri: `at://${did}/place.wisp.fs/zine`,
	cid,
})

type Reply = Record<string, unknown> | Response | Error | 'hang'

const refusal = (status: number, error: string) => Response.json({ error, message: error }, { status })

/** An account whose wisp gives these replies in turn, repeating the last; keeps what it was asked. */
function scripted(did: Did, ...replies: Reply[]) {
	const asked: URLSearchParams[] = []
	const manifest = manifestOf(did)
	const clients = clientsFor(
		did,
		async (pathname) => {
			const url = new URL(pathname, 'https://pds.invalid')
			expect(url.pathname).toBe('/xrpc/place.wisp.v2.site.awaitRecord')
			asked.push(url.searchParams)
			const reply = replies[Math.min(asked.length, replies.length) - 1]
			// Never answers, not even to being aborted.
			if (reply === 'hang') return new Promise<Response>(() => {})
			if (reply instanceof Error) throw reply
			if (reply instanceof Response) return reply.clone()
			return Response.json({ uri: manifest.uri, cid: manifest.cid, revision: asked.length, ...reply })
		},
		'did:web:wisp.place',
	)
	return { clients, manifest, asked }
}

const follow = async (
	{ clients, manifest }: Pick<ReturnType<typeof scripted>, 'clients' | 'manifest'>,
	timing: Partial<RolloutTiming> = {},
	signal = new AbortController().signal,
) => {
	const seen: Rollout[] = []
	await followRollout({
		clients,
		manifest,
		signal,
		onChange: (rollout) => seen.push(rollout),
		timing: { ...TIMING, ...timing },
	})
	return seen
}

describe('following a deploy until it is live', () => {
	test('asks about the exact record, then waits for news after what it has seen', async () => {
		const wisp = scripted(
			ANA,
			{ status: 'waiting', revision: 0 },
			{ status: 'processing', revision: 4, filesCompleted: 3, filesTotal: 12 },
			{ status: 'propagating', revision: 7, pendingEdges: ['fra', 'sjc'] },
			{ status: 'live', revision: 8 },
		)
		expect(await follow(wisp)).toEqual([
			{ status: 'waiting' },
			{ status: 'processing', filesCompleted: 3, filesTotal: 12 },
			{ status: 'propagating', edgesLeft: 2 },
			{ status: 'live' },
		])
		expect(wisp.asked.map((params) => params.get('after'))).toEqual([null, '0', '4', '7'])
		expect(wisp.asked[0]?.get('uri')).toBe(wisp.manifest.uri)
		expect(wisp.asked[0]?.get('cid')).toBe(wisp.manifest.cid)
	})

	test.each(['rejected', 'superseded'] as const)('stops asking once it is %s', async (status) => {
		const wisp = scripted(ANA, { status, ...(status === 'rejected' ? { reason: 'too_many_files' } : {}) })
		expect(await follow(wisp)).toMatchObject([{ status }])
		expect(wisp.asked).toHaveLength(1)
	})

	test('rides out busy servers and a dropped network without saying anything', async () => {
		const wisp = scripted(
			ANA,
			refusal(503, 'Unavailable'),
			new TypeError('Failed to fetch'),
			refusal(429, 'Overloaded'),
			{ status: 'processing', revision: 2 },
			refusal(502, 'UpstreamFailure'),
			{ status: 'live', revision: 3 },
		)
		expect(await follow(wisp)).toMatchObject([{ status: 'processing' }, { status: 'live' }])
		expect(wisp.asked).toHaveLength(6)
		// A failure does not lose the place.
		expect(wisp.asked[5]?.get('after')).toBe('2')
	})

	test('does not repeat a request that was refused, such as by a sign-in from before this existed', async () => {
		for (const [reply, why] of [
			[refusal(403, 'InsufficientScope'), 'signIn'],
			[refusal(401, 'AuthenticationRequired'), 'signIn'],
			[refusal(400, 'InvalidRequest'), 'unavailable'],
			[refusal(501, 'MethodNotImplemented'), 'unavailable'],
		] as const) {
			const wisp = scripted(ANA, reply)
			expect(await follow(wisp)).toEqual([{ status: 'unconfirmed', why }])
			expect(wisp.asked).toHaveLength(1)
		}
	})

	test('an answer about another version is never taken for this one', async () => {
		const wisp = scripted(ANA, { status: 'live', cid: 'bafyreisomeoneelse' })
		expect(await follow(wisp)).toEqual([{ status: 'unconfirmed', why: 'unavailable' }])
	})
})

describe('giving up', () => {
	test('still going at the deadline is unconfirmed, not failed', async () => {
		const seen = await follow(scripted(ANA, { status: 'processing' }), { deadline: 40 })
		expect(seen.at(-1)).toEqual({ status: 'unconfirmed', why: 'timeout' })
		expect(seen.slice(0, -1).every((rollout) => rollout.status === 'processing')).toBe(true)
	})

	test('holds to the deadline when wisp only fails, or never answers', async () => {
		for (const reply of [refusal(503, 'Unavailable'), 'hang'] as const) {
			const seen = await follow(scripted(ANA, reply), { deadline: 40 })
			expect(seen).toEqual([{ status: 'unconfirmed', why: 'unavailable' }])
		}
	})

	test('asks again when one request dies', async () => {
		const wisp = scripted(ANA, 'hang', { status: 'live' })
		expect(await follow(wisp, { request: 10 })).toEqual([{ status: 'live' }])
	})

	test('quick unchanged answers do not turn into a busy loop', async () => {
		const wisp = scripted(ANA, { status: 'waiting', revision: 0 })
		await follow(wisp, { deadline: 100, pace: 30 })
		expect(wisp.asked.length).toBeLessThanOrEqual(5)
	})

	test('says nothing more once it is told to stop, even with a request out', async () => {
		const stop = new AbortController()
		const wisp = scripted(ANA, 'hang')
		const following = follow(wisp, {}, stop.signal)
		stop.abort()
		expect(await following).toEqual([])
	})
})

describe('on the account that deployed', () => {
	test("each account's deploy is followed through its own connection", async () => {
		const ana = scripted(ANA, { status: 'processing' }, { status: 'live' })
		const neko = scripted(NEKO, refusal(403, 'InsufficientScope'))
		const [anas, nekos] = await Promise.all([follow(ana), follow(neko)])
		expect(anas.at(-1)).toEqual({ status: 'live' })
		expect(nekos).toEqual([{ status: 'unconfirmed', why: 'signIn' }])
		expect(ana.asked.every((params) => params.get('uri')?.includes(ANA))).toBe(true)
		expect(neko.asked.every((params) => params.get('uri')?.includes(NEKO))).toBe(true)
	})

	test('an account signed out meanwhile ends as unconfirmed', async () => {
		const world = createWorld()
		world.network.revoke(ANA)
		expect(await follow({ clients: world.ana, manifest: manifestOf(ANA) })).toEqual([
			{ status: 'unconfirmed', why: 'signIn' },
		])
	})
})
