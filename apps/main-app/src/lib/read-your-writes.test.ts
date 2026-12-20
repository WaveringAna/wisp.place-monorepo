import { describe, expect, test } from 'bun:test'
import {
	createReadYourWritesCookie,
	createReplayWait,
	formatLsn,
	type Lsn,
	parseLsn,
	READ_YOUR_WRITES_MAX_AGE_MS,
} from './read-your-writes'

describe('LSN text', () => {
	test('parses both halves as hex and orders across the 32-bit boundary', () => {
		expect(parseLsn('0/0')).toBe(0n)
		expect(parseLsn('16/B374D848')).toBe((0x16n << 32n) | 0xb374d848n)
		// 1/0 is past every position in segment 0, however large its offset.
		expect(parseLsn('1/0')! > parseLsn('0/FFFFFFFF')!).toBe(true)
		expect(formatLsn(parseLsn('16/B374D848')!)).toBe('16/B374D848')
	})

	test('rejects anything that is not pg_lsn text', () => {
		for (const text of [null, undefined, '', '16', '16/', '/1', 'G/1', '123456789/0', '1/2/3', ' 1/2']) {
			expect(parseLsn(text)).toBeNull()
		}
	})
})

describe('read-your-writes cookie', () => {
	let clock = 1_000_000
	const cookie = createReadYourWritesCookie({ secret: 'secret', secure: true, now: () => clock })
	const header = (value: string) => `did=x; ${cookie.name}=${value}`

	test('round-trips a position, scoped to the API and short-lived', () => {
		const lsn = parseLsn('16/B374D848')!
		expect(cookie.minLsn(header(cookie.valueFor(lsn)))).toBe(lsn)
		expect(cookie.name).toBe('__Secure-wisp-ryw')
		expect(cookie.attributes).toEqual({ httpOnly: true, secure: true, sameSite: 'strict', path: '/api', maxAge: 30 })
		expect(createReadYourWritesCookie({ secret: 'secret', secure: false }).name).toBe('wisp-ryw')
	})

	test('ignores a value signed with another secret, or edited after signing', () => {
		const value = cookie.valueFor(100n)
		const other = createReadYourWritesCookie({ secret: 'other', secure: true, now: () => clock })
		expect(other.minLsn(header(value))).toBeNull()
		const [version, , issuedAt, signature] = value.split('.')
		expect(cookie.minLsn(header([version, 'ffffffff', issuedAt, signature].join('.')))).toBeNull()
		expect(cookie.minLsn(header([version, '64', String(clock + 1), signature].join('.')))).toBeNull()
		for (const junk of ['', '1', '1.64.1', '2.64.1.x', `${value}.extra`]) {
			expect(cookie.minLsn(header(junk))).toBeNull()
		}
	})

	test('expires once replay has long caught up, and refuses one from the future', () => {
		const value = cookie.valueFor(100n)
		const issued = clock
		clock = issued + READ_YOUR_WRITES_MAX_AGE_MS
		expect(cookie.minLsn(header(value))).toBe(100n)
		clock = issued + READ_YOUR_WRITES_MAX_AGE_MS + 1
		expect(cookie.minLsn(header(value))).toBeNull()
		clock = issued - 6_000
		expect(cookie.minLsn(header(value))).toBeNull()
		clock = issued
	})

	test('takes the newest of several copies', () => {
		const older = cookie.valueFor(100n)
		const newer = cookie.valueFor(200n)
		expect(cookie.minLsn(`${cookie.name}=${newer}; ${cookie.name}=${older}`)).toBe(200n)
		expect(cookie.minLsn(`${cookie.name}=${older}; ${cookie.name}=garbage`)).toBe(100n)
		expect(cookie.minLsn(null)).toBeNull()
	})
})

describe('replay wait', () => {
	/** A replica whose replayed position the test moves, with a clock the sleeps advance. */
	const replica = (positions: Array<Lsn | null | Error>) => {
		let clock = 0
		const checks: number[] = []
		const sleeps: number[] = []
		let errors = 0
		const wait = createReplayWait({
			readReplayLsn: async () => {
				checks.push(clock)
				const next = positions.length > 1 ? positions.shift()! : positions[0]!
				if (next instanceof Error) throw next
				return next
			},
			onError: () => {
				errors++
			},
			sleep: async (ms) => {
				sleeps.push(ms)
				clock += ms
			},
			now: () => clock,
		})
		return { wait, checks, sleeps, errors: () => errors }
	}

	test('answers at once when the replica has already replayed the write', async () => {
		const r = replica([500n])
		expect(await r.wait.reached(400n)).toBe(true)
		expect(r.checks).toEqual([0])
		expect(r.sleeps).toEqual([])
	})

	test('polls with short sleeps until replay passes the write', async () => {
		const r = replica([100n, 200n, 400n])
		expect(await r.wait.reached(400n)).toBe(true)
		expect(r.checks).toEqual([0, 10, 30])
		expect(r.wait.known()).toBe(400n)
	})

	test('gives up after about 200 ms so the request can read the primary', async () => {
		const r = replica([100n])
		expect(await r.wait.reached(400n)).toBe(false)
		expect(r.sleeps).toEqual([10, 20, 30, 40, 50, 50])
		expect(r.sleeps.reduce((a, b) => a + b, 0)).toBe(200)
		expect(r.checks).toHaveLength(7)
	})

	test('a failed check falls back at once and tells the circuit', async () => {
		const r = replica([new Error('connection reset')])
		expect(await r.wait.reached(1n)).toBe(false)
		expect(r.errors()).toBe(1)
		expect(r.checks).toHaveLength(1)
	})

	test('a primary as the read endpoint, with nothing to replay, never satisfies a wait', async () => {
		const r = replica([null])
		expect(await r.wait.reached(1n)).toBe(false)
	})

	test('remembers what it saw, and what the probe saw, so later waits skip the query', async () => {
		const r = replica([300n])
		expect(await r.wait.reached(300n)).toBe(true)
		expect(await r.wait.reached(250n)).toBe(true)
		r.wait.observe(900n)
		r.wait.observe(null)
		r.wait.observe(600n)
		expect(await r.wait.reached(900n)).toBe(true)
		expect(r.checks).toHaveLength(1)
		expect(r.wait.known()).toBe(900n)
	})

	test('concurrent waiters share one in-flight check', async () => {
		let release: (lsn: Lsn) => void = () => {}
		let calls = 0
		const wait = createReplayWait({
			readReplayLsn: () => {
				calls++
				return new Promise<Lsn>((resolve) => {
					release = resolve
				})
			},
		})
		const waiting = Promise.all([wait.reached(10n), wait.reached(20n), wait.reached(5n)])
		release(50n)
		expect(await waiting).toEqual([true, true, true])
		expect(calls).toBe(1)
	})

	test('a replica too slow to answer still ends the wait within the budget', async () => {
		let calls = 0
		const wait = createReplayWait({
			readReplayLsn: () => {
				calls++
				return new Promise<Lsn>(() => {})
			},
			budgetMs: 20,
		})
		const started = performance.now()
		expect(await wait.reached(1n)).toBe(false)
		expect(performance.now() - started).toBeLessThan(200)
		expect(calls).toBe(1)
	})
})
