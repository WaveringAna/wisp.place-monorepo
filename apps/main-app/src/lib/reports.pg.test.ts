import { afterAll, beforeAll, beforeEach, describe, expect, test } from 'bun:test'
import { SQL } from 'bun'
import { createReportStore, parseReport } from './reports'

// Runs only against a disposable local database, e.g.
// TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55432/wisp_main_app_test NODE_ENV=test bun test reports.pg
const enabled = Boolean(process.env.TEST_DATABASE_URL)
const READER = 'wisp_report_test_reader'

const scam = () => parseReport({ id: crypto.randomUUID(), url: 'https://bad.wisp.place/', kind: 'scam' })
const intimate = () =>
	parseReport({
		id: crypto.randomUUID(),
		url: 'https://bad.wisp.place/',
		kind: 'intimate',
		which: 'the first',
		who: 'for',
		noconsent: true,
		reach: 'ada@example.com',
		sign: "Ada'); DROP TABLE moderation_reports; --",
	})

describe.skipIf(!enabled)('reports (postgres)', () => {
	let db: SQL

	beforeAll(async () => {
		;({ db } = await import('./db'))
		const { runDatabaseMigrations } = await import('./migrations')
		await runDatabaseMigrations(db)
	})
	beforeEach(async () => {
		await db`DELETE FROM moderation_reports`
	})
	afterAll(async () => {
		await db`DELETE FROM moderation_reports`
	})

	test('only an intimate picture gets the 48 hours', async () => {
		const save = createReportStore(db)
		const number = await save(intimate())
		await save(scam())
		const rows = await db`
			SELECT number, kind, signature, mail_state, EXTRACT(EPOCH FROM deadline_at - created_at)::int AS seconds
			FROM moderation_reports ORDER BY kind
		`
		expect([...rows]).toEqual([
			{
				number,
				kind: 'intimate',
				signature: "Ada'); DROP TABLE moderation_reports; --",
				mail_state: 'waiting',
				seconds: 48 * 3600,
			},
			{ number: expect.any(String), kind: 'scam', signature: '', mail_state: 'waiting', seconds: null },
		])
	})

	test('the same form sent again is the same report, also at the same time', async () => {
		const save = createReportStore(db)
		const report = scam()
		const numbers = await Promise.all([save(report), save(report), save(report)])
		expect(new Set([...numbers, await save(report)]).size).toBe(1)
		expect((await db`SELECT count(*)::int AS count FROM moderation_reports`)[0].count).toBe(1)
	})

	test('a flood stops at the hourly and the daily cap, and a known report still gets its number', async () => {
		const save = createReportStore(db, { perHour: 2, perDay: 3 })
		const first = scam()
		const number = await save(first)
		expect(await save(scam())).not.toBeNull()
		expect(await save(scam())).toBeNull()
		expect(await save(first)).toBe(number)
		await db`UPDATE moderation_reports SET created_at = now() - interval '2 hours'`
		expect(await save(scam())).not.toBeNull()
		expect(await save(scam())).toBeNull()
	})

	test("the deployment guide's read role cannot read reports, and would be refused if it could", async () => {
		await db.unsafe(`
			DO $$ BEGIN
				IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '${READER}') THEN
					CREATE ROLE ${READER} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT;
				END IF;
			END $$;
			GRANT USAGE ON SCHEMA public TO ${READER};
			REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA public FROM ${READER};
			GRANT SELECT ON TABLE public.domains, public.custom_domains, public.site_cache, public.supporter TO ${READER};
			ALTER ROLE ${READER} SET default_transaction_read_only = on;
			GRANT EXECUTE ON FUNCTION public.wisp_replica_receiver_status() TO ${READER};
		`)
		const { createReadEndpointProbe } = await import('./database-read-probe')
		const url = new URL(process.env.TEST_DATABASE_URL!)
		url.username = READER
		url.password = ''
		const reader = new SQL(url.toString(), { max: 1 })
		try {
			const probe = createReadEndpointProbe({ sql: reader, timeoutMs: 5000, receiverFreshnessMs: 30_000 })
			expect((await probe()).sensitiveDataRestricted).toBe(true)
			await expect(reader`SELECT number FROM moderation_reports`.execute()).rejects.toThrow('permission denied')
			await db.unsafe(`GRANT SELECT (number) ON moderation_reports TO ${READER}`)
			expect((await probe()).sensitiveDataRestricted).toBe(false)
		} finally {
			await reader.close()
			await db.unsafe(`DROP OWNED BY ${READER}; DROP ROLE ${READER}`)
		}
	})
})
