import { describe, expect, test } from 'bun:test'
import { type DeployProgress, DeployProgressError } from '../lib/deploy-progress'
import { bearer, CALLER, call, deps, jwt, OTHER, signedCall } from './xrpc-test-kit'

const NSID = 'place.wisp.v2.site.awaitRecord'
const CID = `bafyrei${'a'.repeat(52)}`
const URI = `at://${CALLER}/place.wisp.fs/blog`

const query = (params: Record<string, string>) => new URLSearchParams(params).toString()

const answering = (read: DeployProgress['read']) => deps({ deployProgress: { read } })

describe('site.awaitRecord', () => {
	test("answers the caller's own deploy, uncached", async () => {
		const asked: unknown[] = []
		const routeDeps = answering(async (target, options) => {
			asked.push([target, options?.after])
			return { status: 'propagating', revision: 129, filesCompleted: 4, filesTotal: 4, pendingEdges: ['west'] }
		})
		const response = await signedCall(routeDeps, NSID, { query: query({ uri: URI, cid: CID, after: '128' }) })
		expect(response.status).toBe(200)
		expect(response.headers.get('cache-control')).toBe('no-store')
		expect(await response.json()).toEqual({
			uri: URI,
			cid: CID,
			status: 'propagating',
			revision: 129,
			filesCompleted: 4,
			filesTotal: 4,
			pendingEdges: ['west'],
		})
		expect(asked).toEqual([[{ did: CALLER, rkey: 'blog', cid: CID }, 128]])
	})

	test('needs a service JWT for this method', async () => {
		const path = `/xrpc/${NSID}?${query({ uri: URI, cid: CID })}`
		const anonymous = await call(deps(), path)
		expect(anonymous.status).toBe(401)
		expect(await anonymous.json()).toMatchObject({ error: 'AuthenticationRequired' })

		const wrongMethod = await call(deps(), path, { headers: bearer(await jwt('place.wisp.v2.site.getList')) })
		expect(wrongMethod.status).toBe(401)
	})

	test.each([
		['another account', { uri: `at://${OTHER}/place.wisp.fs/blog`, cid: CID }],
		['a handle', { uri: 'at://caller.example/place.wisp.fs/blog', cid: CID }],
		['another collection', { uri: `at://${CALLER}/place.wisp.subfs/blog`, cid: CID }],
		['no record key', { uri: `at://${CALLER}/place.wisp.fs`, cid: CID }],
		['a fragment', { uri: `${URI}#/root`, cid: CID }],
		['a malformed CID', { uri: URI, cid: 'bafy' }],
		['a missing CID', { uri: URI }],
		['a negative revision', { uri: URI, cid: CID, after: '-1' }],
		['an unsafe revision', { uri: URI, cid: CID, after: '9007199254740992' }],
		['a fractional revision', { uri: URI, cid: CID, after: '1.5' }],
	])('refuses %s before reading anything', async (_name, params) => {
		const response = await signedCall(deps(), NSID, { query: query(params as Record<string, string>) })
		expect(response.status).toBe(400)
		expect(await response.json()).toMatchObject({ error: 'InvalidRequest' })
	})

	test.each([
		['overloaded', 429, 'Overloaded'],
		['unavailable', 503, 'Unavailable'],
	] as const)('reports %s as a named error worth retrying', async (kind, status, error) => {
		const routeDeps = answering(async () => {
			throw new DeployProgressError(kind, 'try again')
		})
		const response = await signedCall(routeDeps, NSID, { query: query({ uri: URI, cid: CID }) })
		expect(response.status).toBe(status)
		expect(response.headers.get('retry-after')).toBe('1')
		expect(await response.json()).toEqual({ error, message: 'try again' })
	})

	test('tells the wait when the client disconnects', async () => {
		const reading = Promise.withResolvers<void>()
		const aborted = Promise.withResolvers<void>()
		const routeDeps = answering(async (_target, options) => {
			reading.resolve()
			options?.signal?.addEventListener('abort', () => aborted.resolve(), { once: true })
			await aborted.promise
			return { status: 'waiting', revision: 0 }
		})
		const controller = new AbortController()
		const pending = call(routeDeps, `/xrpc/${NSID}?${query({ uri: URI, cid: CID, after: '0' })}`, {
			headers: bearer(await jwt(NSID)),
			signal: controller.signal,
		})
		await reading.promise
		controller.abort()
		await aborted.promise
		await pending
	})
})
