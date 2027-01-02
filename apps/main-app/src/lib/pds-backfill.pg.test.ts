import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { resolveLabelerDid, takenDownAccounts } from '@wispplace/atproto-utils'
import { LABELER_SCHEMA_STATEMENTS } from '@wispplace/database'
import { SQL } from 'bun'
import { createPdsBackfill } from './pds-backfill'

// Runs only against a disposable local database, in a schema of its own:
// TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55432/wisp_main_app_test bun test pds-backfill.pg
const url = process.env.TEST_DATABASE_URL
const schema = `backfill_${Math.random().toString(36).slice(2, 10)}`
const LABELER = 'did:plc:labeler'

test('the labeler defaults to moderation.wisp.place, and off is off', () => {
	expect(resolveLabelerDid({})).toStartWith('did:plc:')
	expect(resolveLabelerDid({ WISP_LABELER_DID: ' ' })).toBe(resolveLabelerDid({}))
	expect(resolveLabelerDid({ WISP_LABELER_DID: LABELER })).toBe(LABELER)
	expect(resolveLabelerDid({ WISP_LABELER_DID: ' off ' })).toBeNull()
})

describe.skipIf(!url)('taken-down accounts (postgres)', () => {
	let admin: SQL
	let db: SQL

	beforeAll(async () => {
		admin = new SQL(url as string, { max: 1 })
		await admin.unsafe(`CREATE SCHEMA ${schema}`)
		db = new SQL(`${url}${url?.includes('?') ? '&' : '?'}search_path=${schema}`, { max: 1 })
		await db`CREATE TABLE site_cache (did TEXT, rkey TEXT, record_cid TEXT, file_cids JSONB, cold_synced BOOLEAN,
			PRIMARY KEY (did, rkey))`
	})

	afterAll(async () => {
		await db.close()
		await admin.unsafe(`DROP SCHEMA ${schema} CASCADE`)
		await admin.close()
	})

	const label = (uri: string, { neg = false, exp = null as string | null, src = LABELER } = {}) => db`
		INSERT INTO labeler_labels (src, uri, val, neg, exp, cts, sig)
		VALUES (${src}, ${uri}, '!takedown', ${neg}, ${exp}, '2026-01-01T00:00:00.000Z', ${Buffer.from('sig')})`

	test('follow the newest label and holds, and a failed read is an error', async () => {
		expect(await takenDownAccounts(db, LABELER)).toEqual([])
		for (const statement of LABELER_SCHEMA_STATEMENTS) await db.unsafe(statement)
		await label('did:plc:active')
		await label('did:plc:expired', { exp: '2001-01-01T00:00:00Z' })
		await label('did:plc:lifted')
		await label('did:plc:lifted', { neg: true })
		await label('did:plc:victim', { src: 'did:plc:stranger' })
		await label('at://did:plc:site/place.wisp.fs/shop')
		await db`INSERT INTO moderation_holds (subject) VALUES ('did:plc:held')`
		await db`INSERT INTO moderation_holds (subject, released_at) VALUES ('did:plc:released', now())`
		expect((await takenDownAccounts(db, LABELER)).sort()).toEqual(['did:plc:active', 'did:plc:held'])
		expect(await takenDownAccounts(db, null)).toEqual([])

		await db`ALTER TABLE moderation_holds RENAME COLUMN released_at TO gone`
		expect(takenDownAccounts(db, LABELER)).rejects.toThrow()
		await db`ALTER TABLE moderation_holds RENAME COLUMN gone TO released_at`
	})

	test('are not listed on their PDS and get no placeholder rows', async () => {
		const asked: string[] = []
		const backfill = createPdsBackfill({ db, connectRedis: async () => null, labelerDid: LABELER })
		const page = async (did: string) => {
			asked.push(did)
			return { records: [{ uri: `at://${did}/place.wisp.fs/site`, cid: 'bafy' }] }
		}
		for (const did of ['did:plc:active', 'did:plc:held'])
			expect(await backfill(did, page)).toEqual({ found: 0, queued: 0 })
		expect(asked).toEqual([])
		expect((await backfill('did:plc:lifted', page)).found).toBe(1)
		expect(asked).toEqual(['did:plc:lifted'])
		expect(await db`SELECT did FROM site_cache`).toHaveLength(1)
	})
})
