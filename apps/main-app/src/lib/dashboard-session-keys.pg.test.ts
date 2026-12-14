import { describe, expect, test } from 'bun:test'

// Runs only against a disposable local database, e.g.
// TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55432/wisp_main_app_test NODE_ENV=test bun test dashboard-session-keys.pg
const enabled = Boolean(process.env.TEST_DATABASE_URL)

describe.skipIf(!enabled)('dashboard session keys (postgres)', () => {
	const setup = async () => {
		const { db } = await import('./db')
		const { runDatabaseMigrations } = await import('./migrations')
		const { createDashboardSessionKeyStore } = await import('./dashboard-session-keys')
		await runDatabaseMigrations(db)
		const run = `${Date.now().toString(36)}${Math.random().toString(36).slice(2, 7)}`
		const row = (name: string, at: number, device = `device-${run}`) => ({
			jkt: `${name}-${run}`,
			deviceHash: device,
			kid: 'key-1',
			createdAt: at,
			lastUsedAt: at,
		})
		return { db, store: createDashboardSessionKeyStore(db), row, run }
	}

	test('records a key once, finds it, and refuses a second insert for the same key', async () => {
		const { store, row } = await setup()
		const key = row('a', 1_000)
		expect(await store.insert(key, 50)).toBe(true)
		expect(await store.find(key.jkt)).toEqual(key)
		expect(await store.insert({ ...key, deviceHash: 'someone-else' }, 50)).toBe(false)
		expect((await store.find(key.jkt))?.deviceHash).toBe(key.deviceHash)
		expect(await store.find('missing')).toBeNull()
	})

	test('parallel first inserts of one key record it exactly once', async () => {
		const { store, row } = await setup()
		const key = row('race', 1_000)
		const results = await Promise.all(Array.from({ length: 8 }, () => store.insert(key, 50)))
		expect(results.filter(Boolean)).toHaveLength(1)
	})

	test('a touch never lands on the creation second, and later touches move forward', async () => {
		const { store, row } = await setup()
		const key = row('touch', 1_000)
		await store.insert(key, 50)
		await store.touch(key.jkt, 1_000)
		expect((await store.find(key.jkt))?.lastUsedAt).toBe(1_001)
		await store.touch(key.jkt, 5_000)
		expect((await store.find(key.jkt))?.lastUsedAt).toBe(5_000)
	})

	test('a device keeps only its most recently used keys; other devices are untouched', async () => {
		const { db, store, row, run } = await setup()
		const other = row('other', 1, `other-${run}`)
		await store.insert(other, 2)
		for (const [name, at] of [
			['k1', 100],
			['k2', 200],
			['k3', 300],
		] as const) {
			await store.insert(row(name, at), 2)
		}
		const kept = await db`SELECT jkt FROM dashboard_session_keys WHERE device_hash = ${`device-${run}`} ORDER BY jkt`
		expect(kept.map((entry: { jkt: string }) => entry.jkt)).toEqual([`k2-${run}`, `k3-${run}`])
		expect(await store.find(other.jkt)).not.toBeNull()
	})

	test('remove forgets a key', async () => {
		const { store, row } = await setup()
		const key = row('gone', 1_000)
		await store.insert(key, 50)
		await store.remove(key.jkt)
		expect(await store.find(key.jkt)).toBeNull()
	})

	test('cleanup drops keys idle for 100 days and sign-ins abandoned after one use, nothing else', async () => {
		const { db, store, row } = await setup()
		const { deleteExpiredOAuthRows, DASHBOARD_KEY_IDLE_S, DASHBOARD_KEY_ABANDONED_S } = await import('./oauth-cleanup')
		const now = 2_000_000_000
		const day = 24 * 60 * 60
		const keys = {
			idle: { ...row('idle', now - 200 * day), lastUsedAt: now - DASHBOARD_KEY_IDLE_S - 1 },
			active: { ...row('active', now - 200 * day), lastUsedAt: now - 99 * day },
			abandoned: row('abandoned', now - DASHBOARD_KEY_ABANDONED_S - 1),
			justStarted: row('just-started', now - 60),
			usedTwice: { ...row('used-twice', now - 3 * day), lastUsedAt: now - 3 * day + 1 },
		}
		for (const key of Object.values(keys)) await store.insert(key, 50)
		const silent = { info: () => {}, debug: () => {}, error: (message: string) => console.error(message) }
		const result = await deleteExpiredOAuthRows(db, silent, now)
		expect(result.dashboardKeys).toBeGreaterThanOrEqual(2)
		const left = Object.fromEntries(
			await Promise.all(Object.entries(keys).map(async ([name, key]) => [name, (await store.find(key.jkt)) !== null])),
		)
		expect(left).toEqual({ idle: false, active: true, abandoned: false, justStarted: true, usedTwice: true })
	})
	test('the core on the real store: a key is signed for from its own browser and refused from another', async () => {
		const { store } = await setup()
		const { JoseKey } = await import('@atproto/jwk-jose')
		const { createDashboardAssertions, jwkThumbprint } = await import('./dashboard-assertion')
		const { joseAssertionKeyset } = await import('./dashboard-assertion-keys')
		const endpoint = 'https://wisp.place/oauth/dashboard-client-assertion'
		const signing = await JoseKey.generate(['ES256'], 'key-pg')
		const now = Math.floor(Date.now() / 1000)
		const assertions = createDashboardAssertions({
			clientId: 'https://wisp.place/oauth/dashboard-client-metadata.json',
			endpoint,
			origin: 'https://wisp.place',
			keys: joseAssertionKeyset(async () => [signing]),
			store,
			now: () => now,
		})
		const pair = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign'])
		const exported = await crypto.subtle.exportKey('jwk', pair.publicKey)
		const jwk = { kty: 'EC', crv: 'P-256', x: exported.x!, y: exported.y! }
		const part = (value: unknown) => Buffer.from(JSON.stringify(value)).toString('base64url')
		const proof = async () => {
			const input = `${part({ typ: 'dpop+jwt', alg: 'ES256', jwk })}.${part({ htm: 'POST', htu: endpoint, iat: now, jti: crypto.randomUUID() })}`
			const signature = await crypto.subtle.sign(
				{ name: 'ECDSA', hash: 'SHA-256' },
				pair.privateKey,
				new TextEncoder().encode(input),
			)
			return `${input}.${Buffer.from(signature).toString('base64url')}`
		}
		const ask = async (deviceCookie: string | null) =>
			assertions.handle({
				origin: 'https://wisp.place',
				dpop: await proof(),
				body: JSON.stringify({ aud: 'https://pds.example.com' }),
				deviceCookie,
				clientAddress: 'pg-test',
			})

		const first = await ask(null)
		expect(first.status).toBe(200)
		const cookie = 'deviceCookie' in first ? (first.deviceCookie ?? null) : null
		expect((await store.find(await jwkThumbprint(jwk)))?.kid).toBe('key-pg')
		expect((await ask(cookie)).status).toBe(200)
		expect((await ask(null)).body).toMatchObject({ error: 'device_mismatch' })
	})
})
