import { afterAll, describe, expect, test } from 'bun:test'
import { TAKEDOWN_SCHEMA_STATEMENTS } from '@wispplace/database'
import postgres from 'postgres'
import type { SignedLabel } from './labels'
import { NCII } from './reasons'
import { createMemoryLabelStore, createPostgresLabelStore, type LabelStore, migrateLabelStore } from './store'

const SRC = 'did:plc:25fzqofm2xkx27bcaicxbyxk'
const sig = new Uint8Array(64).fill(7)
const label = (uri: string, val: string, extra: Partial<SignedLabel> = {}): SignedLabel => ({
	ver: 1,
	src: SRC,
	uri,
	val,
	cts: '2026-10-16T12:00:00.000Z',
	sig,
	...extra,
})

function contract(name: string, open: () => Promise<LabelStore>) {
	describe(name, () => {
		test('appends in order and reads the log back after a cursor', async () => {
			const store = await open()
			const a = await store.append(label('did:plc:aaaaaaaaaaaaaaaaaaaaaaaa', 'spam'), 'n1')
			const b = await store.append(
				label('at://did:plc:aaaaaaaaaaaaaaaaaaaaaaaa/place.wisp.fs/x', '!takedown', {
					cid: 'bafyreie5737gdxlw5i64vzichcalba3z2v5n6icifvx5xytvske7mr3hpm',
					exp: '2030-01-01T00:00:00.000Z',
				}),
				'',
			)
			expect(b.seq).toBeGreaterThan(a.seq)
			expect(await store.latestSeq()).toBe(b.seq)
			const log = await store.after(a.seq - 1, 10)
			expect(log).toEqual([a, b])
			expect(log[1]?.sig).toEqual(sig)
			expect(log[0]).not.toHaveProperty('neg')
			expect(log[0]).not.toHaveProperty('cid')
			expect(await store.after(b.seq, 10)).toEqual([])
		})

		test('current keeps the newest label per uri and value, negations included', async () => {
			const store = await open()
			const uri = 'did:plc:bbbbbbbbbbbbbbbbbbbbbbbb'
			await store.append(label(uri, '!takedown'), '')
			const neg = await store.append(label(uri, '!takedown', { neg: true }), '')
			const spam = await store.append(label(uri, 'spam'), '')
			await store.append(label('did:plc:cccccccccccccccccccccccc', 'spam'), '')
			expect(await store.current([uri], 0, 10)).toEqual([neg, spam])
			expect((await store.current(['did:plc:b*'], 0, 10)).map((l) => l.seq)).toEqual([neg.seq, spam.seq])
			expect(await store.current([uri], neg.seq, 10)).toEqual([spam])
			// LIKE wildcards in a pattern are literal
			expect(await store.current(['did:plc:%'], 0, 10)).toEqual([])
		})

		test('a hold brings a takedown that stands, once, and ends when released', async () => {
			const store = await open()
			const uri = 'did:plc:dddddddddddddddddddddddd'
			const takedown = label(uri, '!takedown')
			await store.append(label(uri, '!takedown', { exp: '2030-01-01T00:00:00.000Z' }), '')
			const placed = await store.hold(takedown, 'first')
			expect(placed.label).toMatchObject({ uri, val: '!takedown' })
			expect(placed.label).not.toHaveProperty('exp')
			expect(placed.purges).toBe(0)
			expect((await store.hold(takedown, 'second')).label).toBeNull()
			expect(await store.holds()).toEqual([{ subject: uri, note: 'first', createdAt: expect.any(String) }])
			expect(await store.isHeld(uri)).toBe(true)
			expect(await store.release(uri)).toBe(true)
			expect(await store.release(uri)).toBe(false)
			expect(await store.isHeld(uri)).toBe(false)
			await store.append(label(uri, '!takedown', { neg: true }), '')
			expect((await store.hold(takedown, '')).label).not.toBeNull()
			expect(await store.holds()).toHaveLength(1)
		})

		test('a private reason takes the note away from the labels, and ends with the takedown', async () => {
			const store = await open()
			const uri = 'did:plc:ffffffffffffffffffffffff'
			const because = { reason: NCII, note: 'hers', moderator: 'did:plc:mod' }
			const labels = [label(uri, '!takedown'), label(uri, 'phishing')]
			expect((await store.takeDown(labels, 'kit', null)).map((l) => l.val)).toEqual(['!takedown', 'phishing'])
			const lift = [label(uri, '!takedown', { neg: true })]
			expect(await store.restore(lift, uri, '')).toMatchObject({ labels: [{ val: '!takedown' }], private: false })
			await store.takeDown([label(uri, '!takedown')], 'hers', because)
			expect(await store.restore(lift, uri, '')).toMatchObject({ private: true })
			expect(await store.restore(lift, uri, '')).toMatchObject({ private: false })
		})
	})
}

contract('memory label store', async () => createMemoryLabelStore())

const databaseUrl = process.env.WISP_TEST_DATABASE_URL
const sql = databaseUrl ? postgres(databaseUrl, { max: 2, onnotice: () => {} }) : null
afterAll(async () => {
	await sql?.end({ timeout: 5 })
})

if (sql) {
	contract('postgres label store', async () => {
		await sql`DROP TABLE IF EXISTS labeler_labels, moderation_holds, moderation_reasons, takedown_purges`
		await migrateLabelStore(sql)
		await migrateLabelStore(sql)
		return createPostgresLabelStore(sql, SRC)
	})

	test('a hold that cannot publish its takedown is not placed, and it tells what was purged before', async () => {
		const store = createPostgresLabelStore(sql, SRC)
		const did = 'did:plc:eeeeeeeeeeeeeeeeeeeeeeee'
		const broken = { ...label(did, '!takedown'), cts: null as unknown as string }
		expect(store.hold(broken, '')).rejects.toThrow()
		expect(await store.isHeld(did)).toBe(false)

		for (const statement of TAKEDOWN_SCHEMA_STATEMENTS.slice(0, 1)) await sql.unsafe(statement)
		await sql`INSERT INTO takedown_purges (did, rkey) VALUES (${did}, 'a'), (${did}, 'b')`
		expect((await store.hold(label(did, '!takedown'), '')).purges).toBe(2)
		expect((await store.hold(label(`at://${did}/place.wisp.fs/a`, '!takedown'), '')).purges).toBe(1)
	})
} else {
	test.skip('postgres label store (set WISP_TEST_DATABASE_URL)', () => {})
}
