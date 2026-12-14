import { describe, expect, test } from 'bun:test'
import { JoseKey } from '@atproto/jwk-jose'
import {
	createDashboardAssertions,
	type DashboardAssertionLimits,
	DEFAULT_DASHBOARD_ASSERTION_LIMITS,
	jwkThumbprint,
	type SessionKeyRow,
	type SessionKeyStore,
} from './dashboard-assertion'
import { joseAssertionKeyset } from './dashboard-assertion-keys'

// Real crypto throughout: P-256 session keys sign real DPoP proofs, and assertions are signed with
// real JoseKey signing keys through the same adapter production uses. Only the store is in memory.

const ORIGIN = 'https://wisp.place'
const ENDPOINT = `${ORIGIN}/oauth/dashboard-client-assertion`
const CLIENT_ID = `${ORIGIN}/oauth/dashboard-client-metadata.json`
const PDS = 'https://pds.example.com'
const START = 1_800_000_000

const encoder = new TextEncoder()
const b64u = (bytes: ArrayBuffer | Uint8Array) =>
	Buffer.from(bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes)).toString('base64url')
const segment = (value: unknown) => b64u(encoder.encode(JSON.stringify(value)))
const decode = (jwt: string, part: 0 | 1) => JSON.parse(Buffer.from(jwt.split('.')[part]!, 'base64url').toString())

/** A browser session key, as the dashboard's OAuth library makes one. */
const sessionKey = async () => {
	const pair = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign', 'verify'])
	const exported = await crypto.subtle.exportKey('jwk', pair.publicKey)
	const jwk = { kty: 'EC', crv: 'P-256', x: exported.x!, y: exported.y! }
	let counter = 0
	const proof = async (
		at: number,
		claims: Record<string, unknown> = {},
		header: Record<string, unknown> = {},
		signer: CryptoKey = pair.privateKey,
	) => {
		const head = segment({ typ: 'dpop+jwt', alg: 'ES256', jwk, ...header })
		const body = segment({
			htm: 'POST',
			htu: ENDPOINT,
			iat: at,
			jti: `jti-${crypto.randomUUID()}-${counter++}`,
			...claims,
		})
		const signature = await crypto.subtle.sign(
			{ name: 'ECDSA', hash: 'SHA-256' },
			signer,
			encoder.encode(`${head}.${body}`),
		)
		return `${head}.${body}.${b64u(signature)}`
	}
	return { jwk, jkt: await jwkThumbprint(jwk), proof, privateKey: pair.privateKey }
}

const memoryStore = () => {
	const rows = new Map<string, SessionKeyRow>()
	const store: SessionKeyStore = {
		async find(jkt) {
			const row = rows.get(jkt)
			return row ? { ...row } : null
		},
		async insert(row, maxPerDevice) {
			if (rows.has(row.jkt)) return false
			rows.set(row.jkt, { ...row })
			const device = [...rows.values()]
				.filter((entry) => entry.deviceHash === row.deviceHash)
				.sort((a, b) => b.lastUsedAt - a.lastUsedAt || b.createdAt - a.createdAt)
			for (const evicted of device.slice(maxPerDevice)) rows.delete(evicted.jkt)
			return true
		},
		async touch(jkt, now) {
			const row = rows.get(jkt)
			if (row) row.lastUsedAt = Math.max(now, row.createdAt + 1)
		},
		async remove(jkt) {
			rows.delete(jkt)
		},
	}
	return { store, rows }
}

const setup = async (options: { limits?: Partial<DashboardAssertionLimits>; loopback?: boolean } = {}) => {
	const keys: JoseKey[] = [await JoseKey.generate(['ES256'], 'key-old')]
	let now = START
	const { store, rows } = memoryStore()
	const warnings: string[] = []
	const assertions = createDashboardAssertions({
		clientId: CLIENT_ID,
		endpoint: ENDPOINT,
		origin: ORIGIN,
		keys: joseAssertionKeyset(async () => keys),
		store,
		now: () => now,
		allowLoopbackAudience: options.loopback,
		limits: { ...DEFAULT_DASHBOARD_ASSERTION_LIMITS, ...options.limits },
		warn: (message) => warnings.push(message),
	})
	const ask = (input: {
		proof: string | null
		cookie?: string | null
		origin?: string | null
		body?: string
		address?: string
	}) =>
		assertions.handle({
			origin: input.origin === undefined ? ORIGIN : input.origin,
			dpop: input.proof,
			body: input.body ?? JSON.stringify({ aud: PDS }),
			deviceCookie: input.cookie ?? null,
			clientAddress: input.address ?? '198.51.100.1',
		})
	return {
		keys,
		rows,
		warnings,
		ask,
		advance: (seconds: number) => {
			now += seconds
		},
		now: () => now,
	}
}

/** What a PDS checks of an assertion: its kid names a published key, and that key's signature verifies. */
const verifiesWithPublishedKey = async (assertion: string, publishedKeys: JoseKey[]) => {
	const { kid } = decode(assertion, 0)
	const published = publishedKeys.find((candidate) => candidate.kid === kid)?.publicJwk as
		| { x: string; y: string }
		| undefined
	if (!published) return false
	const key = await crypto.subtle.importKey(
		'jwk',
		{ kty: 'EC', crv: 'P-256', x: published.x, y: published.y },
		{ name: 'ECDSA', namedCurve: 'P-256' },
		false,
		['verify'],
	)
	const [head, body, signature] = assertion.split('.') as [string, string, string]
	return await crypto.subtle.verify(
		{ name: 'ECDSA', hash: 'SHA-256' },
		key,
		Buffer.from(signature, 'base64url'),
		encoder.encode(`${head}.${body}`),
	)
}

const refusal = (outcome: { status: number; body: unknown }) => ({
	status: outcome.status,
	error: (outcome.body as { error?: string }).error,
})

describe('a new session key', () => {
	test('gets a signed assertion bound to it, a device cookie, and a row pinned to the current key', async () => {
		const { keys, rows, ask, now } = await setup()
		const browser = await sessionKey()
		const outcome = await ask({ proof: await browser.proof(now()) })
		expect(outcome.status).toBe(200)
		if (outcome.status !== 200 || !('assertion' in outcome.body)) throw new Error('refused')
		const { assertion } = outcome.body
		expect(decode(assertion, 0)).toEqual({ alg: 'ES256', typ: 'JWT', kid: 'key-old' })
		expect(decode(assertion, 1)).toEqual({
			iss: CLIENT_ID,
			sub: CLIENT_ID,
			aud: PDS,
			jti: expect.stringMatching(/^[A-Za-z0-9_-]{24}$/),
			iat: now(),
			exp: now() + 60,
			cnf: { jkt: browser.jkt },
		})
		expect(await verifiesWithPublishedKey(assertion, keys)).toBe(true)

		const cookie = 'deviceCookie' in outcome ? outcome.deviceCookie : undefined
		expect(cookie).toMatch(/^[A-Za-z0-9_-]{43}$/)
		const row = rows.get(browser.jkt)
		expect(row).toMatchObject({ kid: 'key-old', createdAt: now(), lastUsedAt: now() })
		// Only a hash of the cookie is stored.
		expect(row?.deviceHash).toBe(new Bun.CryptoHasher('sha256').update(cookie!).digest('hex'))
	})

	test('reuses the device cookie a browser already has', async () => {
		const { rows, ask, now } = await setup()
		const first = await sessionKey()
		const cookie = (await ask({ proof: await first.proof(now()) })) as { deviceCookie: string }
		const second = await sessionKey()
		const outcome = await ask({ proof: await second.proof(now()), cookie: cookie.deviceCookie })
		expect(outcome.status).toBe(200)
		// Handed back unchanged, so the route sets it again and its expiry slides.
		expect('deviceCookie' in outcome && outcome.deviceCookie).toBe(cookie.deviceCookie)
		expect(rows.get(second.jkt)?.deviceHash).toBe(rows.get(first.jkt)?.deviceHash)
	})
})

describe('a known session key', () => {
	test('is signed for again from its own browser, and its last use is written sparingly', async () => {
		const { rows, ask, advance, now } = await setup()
		const browser = await sessionKey()
		const { deviceCookie } = (await ask({ proof: await browser.proof(now()) })) as { deviceCookie: string }
		const created = rows.get(browser.jkt)!.createdAt

		// The token exchange right after the PAR, in the same second: one use is no longer one.
		const exchange = await ask({ proof: await browser.proof(now()), cookie: deviceCookie })
		expect(exchange.status).toBe(200)
		// Every success hands back the presented cookie, so the route renews it.
		expect('deviceCookie' in exchange && exchange.deviceCookie).toBe(deviceCookie)
		expect(rows.get(browser.jkt)?.lastUsedAt).toBe(created + 1)

		advance(30 * 60)
		expect((await ask({ proof: await browser.proof(now()), cookie: deviceCookie })).status).toBe(200)
		expect(rows.get(browser.jkt)?.lastUsedAt).toBe(created + 1)

		advance(31 * 60)
		expect((await ask({ proof: await browser.proof(now()), cookie: deviceCookie })).status).toBe(200)
		expect(rows.get(browser.jkt)?.lastUsedAt).toBe(now())
	})

	test('copied to another browser is refused with device_mismatch', async () => {
		const { ask, now } = await setup()
		const browser = await sessionKey()
		await ask({ proof: await browser.proof(now()) })
		const other = (await ask({ proof: await (await sessionKey()).proof(now()) })) as { deviceCookie: string }

		for (const cookie of [null, other.deviceCookie, 'x'.repeat(43)]) {
			const outcome = await ask({ proof: await browser.proof(now()), cookie })
			expect(refusal(outcome)).toEqual({ status: 403, error: 'device_mismatch' })
			expect('assertion' in outcome.body).toBe(false)
			expect('deviceCookie' in outcome).toBe(false)
		}
	})
})

describe('key rotation', () => {
	test('new sessions sign with the new key while an old session keeps its own', async () => {
		const { keys, rows, ask, now } = await setup()
		const before = await sessionKey()
		const { deviceCookie } = (await ask({ proof: await before.proof(now()) })) as { deviceCookie: string }

		// Rotation puts the new key first in signing order; the old one stays published.
		keys.unshift(await JoseKey.generate(['ES256'], 'key-new'))

		const after = await sessionKey()
		const fresh = await ask({ proof: await after.proof(now()), cookie: deviceCookie })
		expect(decode((fresh.body as { assertion: string }).assertion, 0).kid).toBe('key-new')
		expect(rows.get(after.jkt)?.kid).toBe('key-new')

		const refresh = await ask({ proof: await before.proof(now()), cookie: deviceCookie })
		const refreshAssertion = (refresh.body as { assertion: string }).assertion
		expect(decode(refreshAssertion, 0).kid).toBe('key-old')
		expect(await verifiesWithPublishedKey(refreshAssertion, keys)).toBe(true)
		expect(rows.get(before.jkt)?.kid).toBe('key-old')
	})

	test('a session whose key was retired is told so and forgotten', async () => {
		const { keys, rows, ask, now } = await setup()
		const browser = await sessionKey()
		const { deviceCookie } = (await ask({ proof: await browser.proof(now()) })) as { deviceCookie: string }
		keys.splice(0, keys.length, await JoseKey.generate(['ES256'], 'key-new'))

		const outcome = await ask({ proof: await browser.proof(now()), cookie: deviceCookie })
		expect(refusal(outcome)).toEqual({ status: 409, error: 'key_retired' })
		expect(rows.has(browser.jkt)).toBe(false)
	})
})

describe('refusals', () => {
	test('a request from any other origin', async () => {
		const { ask, now } = await setup()
		const browser = await sessionKey()
		for (const origin of ['https://evil.example', 'http://wisp.place', null]) {
			expect(refusal(await ask({ proof: await browser.proof(now()), origin }))).toEqual({
				status: 403,
				error: 'origin_not_allowed',
			})
		}
	})

	test('every way a DPoP proof can be wrong', async () => {
		const { ask, now, rows } = await setup()
		const browser = await sessionKey()
		const intruder = await sessionKey()
		const at = now()
		const cases: Array<[string, string | null]> = [
			['missing', null],
			['not a JWT', 'abc.def'],
			['typ', await browser.proof(at, {}, { typ: 'JWT' })],
			['alg', await browser.proof(at, {}, { alg: 'ES384' })],
			['a private key in the header', await browser.proof(at, {}, { jwk: { ...browser.jwk, d: 'secret' } })],
			['an RSA key in the header', await browser.proof(at, {}, { jwk: { kty: 'RSA', n: 'x', e: 'AQAB' } })],
			['signature by another key', await browser.proof(at, {}, {}, intruder.privateKey)],
			['htm', await browser.proof(at, { htm: 'GET' })],
			['htu', await browser.proof(at, { htu: `${ENDPOINT}/` })],
			[
				'htu on another origin',
				await browser.proof(at, { htu: 'https://evil.example/oauth/dashboard-client-assertion' }),
			],
			['iat too old', await browser.proof(at - 61)],
			['iat in the future', await browser.proof(at + 61)],
			['no jti', await browser.proof(at, { jti: undefined })],
			['an access token hash', await browser.proof(at, { ath: 'abc' })],
		]
		for (const [label, proof] of cases) {
			const outcome = await ask({ proof })
			expect({ label, ...refusal(outcome) }).toEqual({ label, status: 400, error: 'invalid_dpop_proof' })
		}
		expect(rows.size).toBe(0)
	})

	test('a replayed proof', async () => {
		const { ask, now } = await setup()
		const browser = await sessionKey()
		const proof = await browser.proof(now())
		expect((await ask({ proof })).status).toBe(200)
		expect(refusal(await ask({ proof }))).toEqual({ status: 400, error: 'invalid_dpop_proof' })
	})

	test('a body that does not name an https authorization server origin', async () => {
		const { ask, now } = await setup()
		const browser = await sessionKey()
		for (const body of [
			'not json',
			'[]',
			'{}',
			JSON.stringify({ aud: 42 }),
			JSON.stringify({ aud: 'http://pds.example.com' }),
			JSON.stringify({ aud: 'https://pds.example.com/' }),
			JSON.stringify({ aud: 'https://pds.example.com/oauth' }),
			JSON.stringify({ aud: 'https://user:pass@pds.example.com' }),
			JSON.stringify({ aud: 'https://pds.example.com?x=1' }),
			JSON.stringify({ aud: 'http://127.0.0.1:2583' }),
			JSON.stringify({ aud: PDS, padding: 'x'.repeat(5000) }),
		]) {
			expect({ body: body.slice(0, 60), ...refusal(await ask({ proof: await browser.proof(now()), body })) }).toEqual({
				body: body.slice(0, 60),
				status: 400,
				error: 'invalid_request',
			})
		}
	})

	test('any https origin is a fine aud, and loopback http only where allowed', async () => {
		const strict = await setup()
		expect(
			(
				await strict.ask({
					proof: await (await sessionKey()).proof(strict.now()),
					body: JSON.stringify({ aud: 'https://bsky.social' }),
				})
			).status,
		).toBe(200)
		const devnet = await setup({ loopback: true })
		const outcome = await devnet.ask({
			proof: await (await sessionKey()).proof(devnet.now()),
			body: JSON.stringify({ aud: 'http://localhost:3300' }),
		})
		expect(outcome.status).toBe(200)
	})
})

describe('abuse bounds', () => {
	test('new keys are rate limited per address and per device, known keys are not', async () => {
		const { ask, now, advance } = await setup({ limits: { newKeysPerAddress: 3, newKeysPerDevice: 2 } })
		const first = await sessionKey()
		const { deviceCookie } = (await ask({ proof: await first.proof(now()) })) as { deviceCookie: string }
		expect((await ask({ proof: await (await sessionKey()).proof(now()), cookie: deviceCookie })).status).toBe(200)
		// The device has used its two new keys for this window.
		expect(refusal(await ask({ proof: await (await sessionKey()).proof(now()), cookie: deviceCookie }))).toEqual({
			status: 429,
			error: 'rate_limited',
		})
		// Its known keys keep working.
		expect((await ask({ proof: await first.proof(now()), cookie: deviceCookie })).status).toBe(200)

		// A fresh device behind the same address gets the address's last slot, then none.
		expect((await ask({ proof: await (await sessionKey()).proof(now()) })).status).toBe(200)
		expect(refusal(await ask({ proof: await (await sessionKey()).proof(now()) }))).toEqual({
			status: 429,
			error: 'rate_limited',
		})
		expect((await ask({ proof: await (await sessionKey()).proof(now()), address: '203.0.113.9' })).status).toBe(200)

		advance(60 * 60)
		expect((await ask({ proof: await (await sessionKey()).proof(now()), cookie: deviceCookie })).status).toBe(200)
	})

	test('new keys are bounded per instance whoever asks; known keys still refresh; one warning per window', async () => {
		const { ask, now, advance, warnings } = await setup({
			limits: { newKeysPerInstance: 2, newKeysPerAddress: 100, newKeysPerDevice: 100 },
		})
		// Every request from a fresh address and with no cookie: what a client rotating both looks like.
		let address = 0
		const fresh = async () => ask({ proof: await (await sessionKey()).proof(now()), address: `rotated-${address++}` })
		const known = await sessionKey()
		const { deviceCookie } = (await ask({ proof: await known.proof(now()), address: 'rotated-first' })) as {
			deviceCookie: string
		}
		expect((await fresh()).status).toBe(200)
		expect(refusal(await fresh())).toEqual({ status: 429, error: 'rate_limited' })
		expect(refusal(await fresh())).toEqual({ status: 429, error: 'rate_limited' })
		expect(warnings).toHaveLength(1)
		expect(warnings[0]).not.toContain('rotated')
		// An existing session is never held up by it.
		expect((await ask({ proof: await known.proof(now()), cookie: deviceCookie })).status).toBe(200)

		advance(60 * 60)
		expect((await fresh()).status).toBe(200)
		expect((await fresh()).status).toBe(200)
		expect(refusal(await fresh())).toEqual({ status: 429, error: 'rate_limited' })
		expect(warnings).toHaveLength(2)
	})

	test('a refusal by another limit does not use up the instance limit', async () => {
		const { ask, now } = await setup({ limits: { newKeysPerInstance: 2, newKeysPerAddress: 1 } })
		expect((await ask({ proof: await (await sessionKey()).proof(now()) })).status).toBe(200)
		for (let i = 0; i < 5; i++) {
			expect(refusal(await ask({ proof: await (await sessionKey()).proof(now()) }))).toEqual({
				status: 429,
				error: 'rate_limited',
			})
		}
		expect((await ask({ proof: await (await sessionKey()).proof(now()), address: 'elsewhere' })).status).toBe(200)
	})

	test('a device keeps only its most recently used keys', async () => {
		const { rows, ask, now, advance } = await setup({ limits: { keysPerDevice: 2 } })
		const oldest = await sessionKey()
		const { deviceCookie } = (await ask({ proof: await oldest.proof(now()) })) as { deviceCookie: string }
		advance(10)
		const middle = await sessionKey()
		await ask({ proof: await middle.proof(now()), cookie: deviceCookie })
		advance(10)
		const newest = await sessionKey()
		await ask({ proof: await newest.proof(now()), cookie: deviceCookie })
		expect([...rows.keys()].sort()).toEqual([middle.jkt, newest.jkt].sort())
	})
})
