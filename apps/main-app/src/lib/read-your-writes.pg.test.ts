import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { SQL } from 'bun'
import { Elysia } from 'elysia'
import { signCookie } from 'elysia/utils'
import { createSecretRoutes } from '../routes/secret'
import {
	createDashboardPoolQueries,
	createDashboardReadRouter,
	type DashboardReadRouter,
	readPrimaryWritePosition,
	readReplayPosition,
} from './dashboard-reads'
import { TEST_DATABASE_NAME } from './database-config'
import { createDatabaseReadCircuit, type DatabaseReadCircuit } from './database-read-circuit'
import { createReadEndpointProbe } from './database-read-probe'
import { DASHBOARD_READ_FUNCTIONS } from './migrations'
import { createReplayWait, createWritePositionCapture, dashboardReadYourWritesCookie } from './read-your-writes'
import { authenticateAccount, clearSessionCache, SESSION_COOKIE_NAME } from './wisp-auth'

// Runs only against a disposable local primary and its streaming replica, e.g.
// TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55432/wisp_main_app_test
// TEST_DATABASE_REPLICA_URL=postgres://postgres@127.0.0.1:55433/wisp_main_app_test
// NODE_ENV=test bun test read-your-writes.pg
// The replica URL's role must be able to pause replay (a superuser); the test
// creates the restricted wisp_readonly role the app reads with.
const replicaUrl = process.env.TEST_DATABASE_REPLICA_URL
const enabled = Boolean(process.env.TEST_DATABASE_URL && replicaUrl)

const COOKIE_SECRET = 'read-your-writes-test-secret'
const READ_ROLE = 'wisp_readonly'
const ENCRYPTION_KEY = 'ab'.repeat(32)

/** Counts tagged-template queries, the only kind the dashboard reads issue. */
const counting = (sql: SQL) => {
	let calls = 0
	const counted = new Proxy(sql, {
		apply(target, thisArg, args) {
			calls++
			return Reflect.apply(target, thisArg, args)
		},
	})
	return {
		sql: counted,
		take: () => {
			const taken = calls
			calls = 0
			return taken
		},
	}
}

describe.skipIf(!enabled)('read-your-writes (primary and streaming replica)', () => {
	const did = `did:plc:ryw${Date.now()}${Math.random().toString(36).slice(2, 8)}`
	const originalKey = process.env.WEBHOOK_SECRET_ENCRYPTION_KEY
	let db: SQL
	let replicaAdmin: SQL
	let replicaReader: SQL
	// Set as each step of beforeAll succeeds, so afterAll undoes only what happened.
	let replayControlled = false
	let seeded = false
	let primary: ReturnType<typeof counting>
	let replica: ReturnType<typeof counting>
	let circuit: DatabaseReadCircuit
	let router: DashboardReadRouter
	let app: { handle(request: Request): Promise<Response> }
	let sessionCookie: string

	/** Until the replica has replayed everything the primary has written so far. */
	const replicaCaughtUp = async (): Promise<void> => {
		const target = await readPrimaryWritePosition(db)
		for (let attempt = 0; attempt < 500; attempt++) {
			const replayed = await readReplayPosition(replicaAdmin)
			if (replayed !== null && target !== null && replayed >= target) return
			await Bun.sleep(10)
		}
		throw new Error('replica did not catch up')
	}

	const pauseReplay = async (): Promise<void> => {
		await replicaAdmin`SELECT pg_wal_replay_pause()`
		for (let attempt = 0; attempt < 500; attempt++) {
			const [row] = await replicaAdmin`SELECT pg_get_wal_replay_pause_state() AS state`
			if (row?.state === 'paused') return
			await Bun.sleep(10)
		}
		throw new Error('replay did not pause')
	}
	const resumeReplay = async (): Promise<void> => {
		await replicaAdmin`SELECT pg_wal_replay_resume()`
	}

	const sessionData = (sub: string) =>
		JSON.stringify({
			tokenSet: { sub, iss: 'https://pds.example', expires_at: new Date(Date.now() + 3_600_000).toISOString() },
		})

	const listSecrets = async (extraCookie = ''): Promise<{ names: string[]; ms: number }> => {
		const started = performance.now()
		const response = await app.handle(
			new Request('http://localhost/api/secret', { headers: { cookie: `${sessionCookie}${extraCookie}` } }),
		)
		expect(response.status).toBe(200)
		const body = (await response.json()) as { secrets: Array<{ name: string }> }
		return { names: body.secrets.map((secret) => secret.name), ms: performance.now() - started }
	}

	/** Creates a secret over HTTP and returns the read-your-writes cookie its response set. */
	const createSecret = async (name: string): Promise<string> => {
		const response = await app.handle(
			new Request('http://localhost/api/secret', {
				method: 'POST',
				headers: { cookie: sessionCookie, 'content-type': 'application/json' },
				body: JSON.stringify({ name }),
			}),
		)
		expect(response.status).toBe(200)
		const readYourWrites = dashboardReadYourWritesCookie(COOKIE_SECRET)
		const set = response.headers.getSetCookie().find((value) => value.startsWith(`${readYourWrites.name}=`))
		expect(set).toBeDefined()
		return `; ${set!.split(';')[0]}`
	}

	beforeAll(async () => {
		const primaryUrl = new URL(process.env.TEST_DATABASE_URL!)
		const replicaAdminUrl = new URL(replicaUrl!)
		if (!['localhost', '127.0.0.1', '[::1]'].includes(replicaAdminUrl.hostname)) {
			throw new Error('TEST_DATABASE_REPLICA_URL must be a loopback replica')
		}
		if (replicaAdminUrl.pathname !== `/${TEST_DATABASE_NAME}` || primaryUrl.port === replicaAdminUrl.port) {
			throw new Error(`TEST_DATABASE_REPLICA_URL must name a replica of the ${TEST_DATABASE_NAME} database`)
		}
		process.env.WEBHOOK_SECRET_ENCRYPTION_KEY = ENCRYPTION_KEY
		;({ db } = await import('./db'))

		// As webhook-service creates it; main-app's migrations do not own this table.
		await db`
			CREATE TABLE IF NOT EXISTS webhook_event_logs (
				id BIGSERIAL PRIMARY KEY, owner_did TEXT NOT NULL, rkey TEXT NOT NULL, url TEXT NOT NULL,
				event_kind TEXT NOT NULL, event_did TEXT NOT NULL, event_collection TEXT NOT NULL,
				event_rkey TEXT NOT NULL, cid TEXT, status TEXT NOT NULL, delivered_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
			)
		`
		// The deployment guide's read role, before operations grant the dashboard functions.
		await db.unsafe(`
			DO $$ BEGIN
				IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '${READ_ROLE}') THEN
					CREATE ROLE ${READ_ROLE} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT;
				END IF;
			END $$;
			GRANT CONNECT ON DATABASE ${TEST_DATABASE_NAME} TO ${READ_ROLE};
			GRANT USAGE ON SCHEMA public TO ${READ_ROLE};
			REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA public FROM ${READ_ROLE};
			GRANT SELECT ON TABLE public.domains, public.custom_domains, public.site_cache, public.supporter TO ${READ_ROLE};
			ALTER ROLE ${READ_ROLE} SET default_transaction_read_only = on;
			GRANT EXECUTE ON FUNCTION public.wisp_replica_receiver_status() TO ${READ_ROLE};
			${DASHBOARD_READ_FUNCTIONS.map((signature) => `REVOKE EXECUTE ON FUNCTION ${signature} FROM ${READ_ROLE};`).join('\n')}
		`)

		replicaAdmin = new SQL(replicaAdminUrl.toString(), { max: 2 })
		const readerUrl = new URL(replicaAdminUrl)
		readerUrl.username = READ_ROLE
		readerUrl.password = ''
		replicaReader = new SQL(readerUrl.toString(), { max: 2 })
		replayControlled = true
		primary = counting(db)
		replica = counting(replicaReader)

		const replay = createReplayWait({
			readReplayLsn: () => readReplayPosition(replica.sql),
			onError: () => circuit.recordReadFailure(),
		})
		circuit = createDatabaseReadCircuit({
			configured: true,
			maxReplayLagMs: 2_000,
			// Probed by hand below, so pausing replay tests the wait rather than the circuit.
			probeIntervalMs: 3_600_000,
			cooldownMs: 3_600_000,
			probe: createReadEndpointProbe({
				sql: replicaReader,
				timeoutMs: 1_500,
				receiverFreshnessMs: 30_000,
				onReplayed: (lsn) => replay.observe(lsn),
			}),
		})
		router = createDashboardReadRouter({
			primary: createDashboardPoolQueries(primary.sql),
			replica: createDashboardPoolQueries(replica.sql),
			circuit,
			replay,
		})

		const database = await import('./db')
		const client = {
			restore: async () => {
				throw new Error('the session row should authenticate without a restore')
			},
		}
		// Signed like index.ts's root app, which unsigns the session cookie for every route.
		app = new Elysia({ cookie: { secrets: COOKIE_SECRET, sign: [SESSION_COOKIE_NAME] } })
			.onAfterHandle(
				createWritePositionCapture({
					cookie: dashboardReadYourWritesCookie(COOKIE_SECRET),
					currentWritePosition: () => readPrimaryWritePosition(db),
				}),
			)
			.use(
				createSecretRoutes({
					createWebhookSecret: database.createWebhookSecret,
					deleteWebhookSecret: database.deleteWebhookSecret,
					rotateWebhookSecret: database.rotateWebhookSecret,
					dashboardReads: router,
				})(client as never, COOKIE_SECRET),
			)
		sessionCookie = `${SESSION_COOKIE_NAME}=${await signCookie(did, COOKIE_SECRET)}`

		seeded = true
		await db`
			INSERT INTO oauth_sessions (sub, data, expires_at)
			VALUES (${did}, ${sessionData(did)}, EXTRACT(EPOCH FROM NOW()) + 86400)
		`
		await replicaCaughtUp()
	})

	afterAll(async () => {
		clearSessionCache()
		if (replayControlled) await resumeReplay()
		if (seeded) {
			await db`DELETE FROM oauth_sessions WHERE sub LIKE ${`${did}%`}`
			await db`DELETE FROM webhook_secrets WHERE did = ${did}`
			await db`DELETE FROM webhook_event_logs WHERE owner_did = ${did}`
			await db`DELETE FROM site_addresses WHERE did = ${did}`
			await db`DELETE FROM domains WHERE did = ${did}`
			await db`DELETE FROM site_cache WHERE did = ${did}`
			await db`DELETE FROM private_sites WHERE owner_did = ${did}`
		}
		if (replayControlled) {
			await replicaReader.close()
			await replicaAdmin.close()
		}
		if (originalKey === undefined) delete process.env.WEBHOOK_SECRET_ENCRYPTION_KEY
		else process.env.WEBHOOK_SECRET_ENCRYPTION_KEY = originalKey
	})

	test('the probe sees a restricted, read-only standby, and only then the dashboard grant', async () => {
		const before = await circuit.probeNow()
		expect(before).toMatchObject({
			mode: 'healthy',
			inRecovery: true,
			transactionReadOnly: true,
			sensitiveDataRestricted: true,
			writePrivilegesRestricted: true,
			dashboardReadsGranted: false,
		})
		// Without the grant, reads of private tables go to the primary and still work.
		primary.take()
		expect((await router.forRequest(null).getSessionStatus(did))?.expiresAt).toBeGreaterThan(Date.now() / 1000)
		expect(primary.take()).toBe(1)

		for (const signature of DASHBOARD_READ_FUNCTIONS) {
			await db.unsafe(`GRANT EXECUTE ON FUNCTION ${signature} TO ${READ_ROLE}`)
		}
		await replicaCaughtUp()
		// Executing the functions does not let the role read the tables behind them.
		expect(await circuit.probeNow()).toMatchObject({
			mode: 'healthy',
			sensitiveDataRestricted: true,
			dashboardReadsGranted: true,
		})
		await expect(replicaReader`SELECT data FROM oauth_sessions LIMIT 1`).rejects.toThrow()
	})

	test('every dashboard read answers on the replica as it does on the primary, with no primary query', async () => {
		await db`INSERT INTO site_cache (did, rkey, record_cid, cached_at, updated_at) VALUES (${did}, 'blog', 'bafy-blog', 10, 10)`
		const claim = `ryw-${did.slice(-8)}.wisp.place`
		await db`INSERT INTO domains (domain, did, rkey, created_at) VALUES (${claim}, ${did}, 'blog', 10)`
		await db`INSERT INTO site_addresses (did, rkey, domain) VALUES (${did}, 'blog', ${claim})`
		await db`INSERT INTO webhook_event_logs (owner_did, rkey, url, event_kind, event_did, event_collection, event_rkey, status)
			VALUES (${did}, 'hook', 'https://hooks.example/x', 'create', ${did}, 'place.wisp.fs', 'blog', 'delivered')`
		const siteId = `ryw${Date.now()}`
		await db`INSERT INTO private_sites (site_id, owner_did, name, state, expires_at) VALUES (${siteId}, ${did}, 'notes', 'ready', NULL)`
		for (const [shareId, revoked] of [
			[`${siteId}-a`, false],
			[`${siteId}-b`, true],
			[`${siteId}-c`, false],
		] as const) {
			await db`INSERT INTO private_site_shares (share_id, site_id, token_hash, token_prefix, revoked_at)
				VALUES (${shareId}, ${siteId}, ${`hash-${shareId}`}, 'pfx', ${revoked ? new Date() : null})`
		}
		await replicaCaughtUp()

		const reads = router.forRequest(null)
		const direct = createDashboardPoolQueries(db)
		primary.take()
		replica.take()
		const local = {
			sites: await reads.getSitesWithDomainsForDid(did),
			domains: await reads.getDomainsForDid(did),
			addresses: await reads.getAccountAddresses(did),
			events: await reads.getWebhookEventHistory(did),
			privateSites: await reads.listPrivateSites(did),
			session: await reads.getSessionStatus(did),
		}
		expect(primary.take()).toBe(0)
		expect(replica.take()).toBeGreaterThanOrEqual(6)

		expect(local.sites.map((site) => [site.rkey, site.domains])).toEqual([['blog', [{ type: 'wisp', domain: claim }]]])
		expect(local.domains.wispDomains.map((row) => row.domain)).toEqual([claim])
		expect(local.addresses).toEqual(await direct.dashboard.getAccountAddresses(did))
		expect(local.addresses.pins).toEqual({ blog: claim })
		expect(local.events.map((event) => [event.rkey, event.url, event.status])).toEqual([
			['hook', 'https://hooks.example/x', 'delivered'],
		])
		expect(local.privateSites).toEqual(await direct.dashboard.listPrivateSites(did))
		expect(local.privateSites.map((site) => [site.name, site.activeShares])).toEqual([['notes', 2]])
		expect(local.session).toEqual(await direct.dashboard.getSessionStatus(did))
	})

	test('write then read without lag: the replica has the write and answers it', async () => {
		const wrote = await createSecret('no-lag')
		primary.take()
		const listed = await listSecrets(wrote)
		expect(listed.names).toContain('no-lag')
		expect(primary.take()).toBe(0)
	})

	test('write then read while replay is paused: the cookie sends the read to the primary, which has it', async () => {
		await replicaCaughtUp()
		await pauseReplay()
		try {
			const wrote = await createSecret('during-pause')

			// A browser without the cookie gets the stale replica list: what the cookie is for.
			primary.take()
			expect((await listSecrets()).names).not.toContain('during-pause')
			expect(primary.take()).toBe(0)

			// With it, the read waits its ~200 ms budget for replay, then reads the primary.
			clearSessionCache()
			const listed = await listSecrets(wrote)
			expect(listed.names).toContain('during-pause')
			expect(listed.ms).toBeGreaterThanOrEqual(190)
			expect(listed.ms).toBeLessThan(1_000)
			// The session row and the secret list, both on the primary.
			expect(primary.take()).toBe(2)
		} finally {
			await resumeReplay()
		}

		// Once replay passes the write, the same cookie reads locally again.
		await replicaCaughtUp()
		clearSessionCache()
		const wrote = await createSecret('after-resume')
		await replicaCaughtUp()
		primary.take()
		expect((await listSecrets(wrote)).names).toEqual(expect.arrayContaining(['during-pause', 'after-resume']))
		expect(primary.take()).toBe(0)
	})

	test('write then read while replay catches up within the budget: the read waits and stays local', async () => {
		await replicaCaughtUp()
		await pauseReplay()
		let wrote: string
		try {
			wrote = await createSecret('short-lag')
		} finally {
			setTimeout(() => void resumeReplay(), 60)
		}
		clearSessionCache()
		primary.take()
		const listed = await listSecrets(wrote)
		expect(listed.names).toContain('short-lag')
		expect(listed.ms).toBeGreaterThanOrEqual(40)
		expect(primary.take()).toBe(0)
	})

	test('a sign-in the replica has not replayed falls back to the full restore', async () => {
		await replicaCaughtUp()
		const newcomer = `${did}-new`
		const restores: string[] = []
		const client = {
			restore: async (sub: string) => {
				restores.push(sub)
				return { did: sub }
			},
		}
		const cookies = (sub: string) => ({ [SESSION_COOKIE_NAME]: { value: sub } }) as never
		await pauseReplay()
		try {
			await db`
				INSERT INTO oauth_sessions (sub, data, expires_at)
				VALUES (${newcomer}, ${sessionData(newcomer)}, EXTRACT(EPOCH FROM NOW()) + 86400)
			`
			clearSessionCache()
			expect((await authenticateAccount(client as never, router.forRequest(null), cookies(newcomer)))?.did).toBe(
				newcomer as never,
			)
			expect(restores).toEqual([newcomer])
		} finally {
			await resumeReplay()
		}
		await replicaCaughtUp()
		clearSessionCache()
		expect((await authenticateAccount(client as never, router.forRequest(null), cookies(newcomer)))?.did).toBe(
			newcomer as never,
		)
		expect(restores).toEqual([newcomer])
	})
})
