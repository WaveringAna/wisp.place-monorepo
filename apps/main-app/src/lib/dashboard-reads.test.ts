import { describe, expect, test } from 'bun:test'
import { createDashboardReadRouter, type DashboardPoolQueries } from './dashboard-reads'
import type { DatabaseReadEndpointHealth } from './database-read-circuit'

/** A pool whose every read answers with the pool's name, recording what was asked. */
const pool = (name: string, calls: string[], fail = false): DashboardPoolQueries => {
	const answer = (method: string) => async () => {
		calls.push(`${name}:${method}`)
		if (fail) throw new Error(`${name} is down`)
		return name as never
	}
	const queries = new Proxy({}, { get: (_target, method) => answer(String(method)) })
	return { presentation: queries, dashboard: queries } as unknown as DashboardPoolQueries
}

const health = (
	mode: DatabaseReadEndpointHealth['mode'],
	dashboardReadsGranted = true,
): DatabaseReadEndpointHealth => ({
	configured: true,
	mode,
	usingPrimaryFallback: mode !== 'healthy',
	consecutiveFailures: 0,
	dashboardReadsGranted,
})

/** The circuit's contract as the router sees it: healthy or not, and per-read fallback. */
const circuit = (state: { health: DatabaseReadEndpointHealth; failures: number }) => ({
	health: async () => state.health,
	snapshot: () => state.health,
	async withRead<T>(replicaRead: () => Promise<T>, primaryRead: () => Promise<T>): Promise<T> {
		if (state.health.mode !== 'healthy') return await primaryRead()
		try {
			return await replicaRead()
		} catch {
			state.failures++
			return await primaryRead()
		}
	},
})

const setup = (
	options: {
		mode?: DatabaseReadEndpointHealth['mode']
		granted?: boolean
		replayed?: bigint
		replicaFails?: boolean
	} = {},
) => {
	const calls: string[] = []
	const waits: bigint[] = []
	const state = { health: health(options.mode ?? 'healthy', options.granted ?? true), failures: 0 }
	const router = createDashboardReadRouter({
		primary: pool('primary', calls),
		replica: pool('replica', calls, options.replicaFails),
		circuit: circuit(state),
		replay: {
			reached: async (target) => {
				waits.push(target)
				return (options.replayed ?? 0n) >= target
			},
		},
	})
	return { router, calls, waits, state }
}

describe('dashboard read routing', () => {
	test('without a recent write, reads go to a healthy replica and never wait', async () => {
		const { router, calls, waits } = setup()
		const reads = router.forRequest(null)
		expect(await reads.getSitesWithDomainsForDid('did:x')).toBe('replica' as never)
		expect(await reads.listWebhookSecrets('did:x')).toBe('replica' as never)
		expect(waits).toEqual([])
		expect(calls).toEqual(['replica:getSitesWithDomainsByDid', 'replica:listWebhookSecrets'])
	})

	test('after a write the replica has replayed, reads stay local', async () => {
		const { router, waits } = setup({ replayed: 500n })
		const reads = router.forRequest(400n)
		expect(await reads.getDomainsForDid('did:x')).toBe('replica' as never)
		expect(waits).toEqual([400n])
	})

	test('after a write the replica has not replayed, the whole request reads the primary', async () => {
		const { router, calls, waits } = setup({ replayed: 100n })
		const reads = router.forRequest(400n)
		expect(await reads.getSessionStatus('did:x')).toBe('primary' as never)
		expect(await reads.getAccountAddresses('did:x')).toBe('primary' as never)
		expect(await reads.getSitesWithDomainsForDid('did:x')).toBe('primary' as never)
		// The wait happens once per request, at its first read.
		expect(waits).toEqual([400n])
		expect(calls.every((call) => call.startsWith('primary:'))).toBe(true)
	})

	test('an unhealthy replica sends everything to the primary without waiting', async () => {
		for (const mode of ['unavailable', 'lagging', 'receiver_unhealthy', 'writable', 'unsafe', 'primary'] as const) {
			const { router, calls, waits } = setup({ mode, replayed: 900n })
			const reads = router.forRequest(400n)
			expect(await reads.getDomainsForDid('did:x')).toBe('primary' as never)
			expect(await router.forRequest(null).listPrivateSites('did:x')).toBe('primary' as never)
			expect(waits).toEqual([])
			expect(calls).toEqual(['primary:getDomainsForDid', 'primary:listPrivateSites'])
		}
	})

	test('reads of private tables use the primary until the read role is granted the functions', async () => {
		const { router, calls } = setup({ granted: false })
		const reads = router.forRequest(null)
		expect(await reads.getSitesWithDomainsForDid('did:x')).toBe('replica' as never)
		expect(await reads.getSessionStatus('did:x')).toBe('primary' as never)
		expect(await reads.getWebhookEventHistory('did:x')).toBe('primary' as never)
		expect(calls).toEqual([
			'replica:getSitesWithDomainsByDid',
			'primary:getSessionStatus',
			'primary:getWebhookEventHistory',
		])
	})

	test('a replica read that fails is answered by the primary and counted against the circuit', async () => {
		const { router, calls, state } = setup({ replicaFails: true })
		expect(await router.forRequest(null).listWebhookSecrets('did:x')).toBe('primary' as never)
		expect(calls).toEqual(['replica:listWebhookSecrets', 'primary:listWebhookSecrets'])
		expect(state.failures).toBe(1)
	})

	test('with no read endpoint configured, every read is a primary read', async () => {
		const calls: string[] = []
		const router = createDashboardReadRouter({
			primary: pool('primary', calls),
			circuit: circuit({ health: health('primary'), failures: 0 }),
			replay: {
				reached: async () => {
					throw new Error('must not wait without a replica')
				},
			},
		})
		expect(await router.forRequest(400n).getUserStatus('did:x')).toBe('primary' as never)
		expect(calls).toEqual(['primary:getUserStatus'])
	})
})
