import { afterAll, beforeAll, beforeEach, describe, expect, test } from 'bun:test'
import { Secp256k1Keypair } from '@atproto/crypto'
import { REPORT_KINDS } from '@wispplace/database'
import type postgres from 'postgres'
import { DEFAULT_LABEL_VALUES } from '../config'
import { CSAM } from '../reasons'
import { createLabeler } from '../server'
import { createPostgresLabelStore } from '../store'
import { createModerationApi } from './api'
import { createReportStore } from './reports'
import { createModerationStore, siteUri } from './store'
import { createSiteSync } from './sync'
import { openTestSchema } from './testing'
import type { Report } from './types'

const LABELER = 'did:plc:labelerlabelerlabelerlab'
const ALICE = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa'
const BOB = 'did:plc:bbbbbbbbbbbbbbbbbbbbbbbb'
const EVE = 'did:plc:eeeeeeeeeeeeeeeeeeeeeeee'
const MOD = 'did:plc:mmmmmmmmmmmmmmmmmmmmmmmm'
const TOKEN = 'briefing-token-briefing-token-briefing-token'

const url = process.env.WISP_TEST_DATABASE_URL
const suite = url ? describe : describe.skip

suite('reports (postgres)', () => {
	let database: Awaited<ReturnType<typeof openTestSchema>>
	let sql: postgres.Sql
	let store: ReturnType<typeof createModerationStore>
	let reports: ReturnType<typeof createReportStore>
	let keypair: Secp256k1Keypair

	beforeAll(async () => {
		database = await openTestSchema(url as string)
		sql = database.sql
		store = createModerationStore(sql, LABELER)
		reports = createReportStore(sql, store)
		keypair = await Secp256k1Keypair.create()
	})
	afterAll(() => database.close())
	beforeEach(() => database.empty())

	let second = 1000
	const publish = async (did: string, rkey: string, files: Record<string, string>) => {
		await sql`INSERT INTO site_cache (did, rkey, record_cid, file_cids, updated_at)
			VALUES (${did}, ${rkey}, ${`cid-${rkey}`}, ${sql.json(files)}, ${second++})`
		await createSiteSync({ sql, store, resolveHandle: async (d) => (d === ALICE ? 'alice.test' : null) }).syncAll()
	}
	/** A row as main-app writes it. */
	const receive = async (number: string, kind: string, links: string, hours: number | null = null) => {
		await sql`INSERT INTO moderation_reports (number, request_id, kind, links, contact, signature, deadline_at)
			VALUES (${number}, ${crypto.randomUUID()}, ${kind}, ${links}, 'ada@example.com', 'Ada', now() + ${hours}::int * interval '1 hour')`
		await reports.nameSubjects()
	}
	const report = async (number: string) => (await reports.get(number)) as Report

	test('a report names its sites by every address, and keeps them when the domain moves on', async () => {
		await publish(ALICE, 'shop', { 'a.jpg': 'x' })
		await publish(ALICE, 'blog', { 'a.jpg': 'x' })
		await sql`INSERT INTO domains VALUES ('alice.wisp.place', ${ALICE}, 'shop')`
		await sql`INSERT INTO custom_domains VALUES ('0123456789abcdef', 'shop.example', ${ALICE}, 'shop', true),
			('1', 'unverified.example', ${BOB}, 'x', false)`
		const shop = siteUri(ALICE, 'shop')
		const cases: [string, string[]][] = [
			['https://alice.wisp.place/a.jpg\nshop.example', [shop]],
			[`https://sites.wisp.place/alice.test/blog/`, [siteUri(ALICE, 'blog')]],
			['https://blog--alice.sites.wisp.place/', [siteUri(ALICE, 'blog')]],
			['0123456789abcdef.dns.wisp.place', [shop]],
			[`https://sites.wisp.place/${ALICE}`, [ALICE]],
			['https://unverified.example\nhttps://nobody.wisp.place\nnot a link', []],
		]
		for (const [at, [links, subjects]] of cases.entries()) {
			await receive(`R-${at}`, 'scam', links)
			expect([links, (await report(`R-${at}`)).subjects]).toEqual([links, subjects])
		}
		await sql`DELETE FROM domains`
		await reports.nameSubjects()
		expect((await report('R-0')).subjects).toEqual([shop])
	})

	test('a domain that was unmapped before anybody looked still names its last site', async () => {
		await sql`INSERT INTO domains VALUES ('alice.wisp.place', ${ALICE}, 'shop')`
		await publish(ALICE, 'shop', {})
		await sql`UPDATE domains SET rkey = NULL`
		await receive('R-1', 'scam', 'alice.wisp.place')
		expect((await report('R-1')).subjects).toEqual([siteUri(ALICE, 'shop')])
	})

	test('lists a child first, then by deadline, then by age', async () => {
		await receive('R-old', 'other', 'a.example')
		await receive('R-late', 'intimate', 'a.example', 40)
		await receive('R-soon', 'intimate', 'a.example', 2)
		await receive('R-child', 'child', 'a.example')
		const first = await reports.list('open', null, 3)
		expect(first.open).toBe(4)
		const rest = await reports.list('open', first.cursor, 3)
		expect([...first.items, ...rest.items].map((r) => r.number)).toEqual(['R-child', 'R-soon', 'R-late', 'R-old'])
	})

	test('finds the very same pictures elsewhere, also of a site that was purged', async () => {
		await publish(ALICE, 'gallery', { 'index.html': 'page', '1.jpg': 'one', 'v.mp4': 'two', 'style.css': 'css' })
		await publish(BOB, 'mirror', { 'copied.png': 'one', 'style.css': 'css', 'index.html': 'page' })
		await publish(BOB, 'template', { 'style.css': 'css', 'index.html': 'page' })
		await publish(ALICE, 'second', { '1.jpg': 'one' })
		await receive('R-1', 'intimate', `sites.wisp.place/${ALICE}/gallery/`, 48)
		// One the queue has not seen yet is a copy all the same.
		await sql`INSERT INTO site_cache (did, rkey, record_cid, file_cids, updated_at)
			VALUES (${EVE}, 'new', 'c', ${sql.json({ 'x/1.jpg': 'one' })}, 1)`
		const expected = {
			compared: 2,
			truncated: false,
			copies: [
				{ uri: siteUri(ALICE, 'second'), site: { handle: 'alice.test' }, files: [{ path: '1.jpg', same: '1.jpg' }] },
				{ uri: siteUri(BOB, 'mirror'), site: { files: 3 }, files: [{ path: 'copied.png', same: '1.jpg' }] },
				{ uri: siteUri(EVE, 'new'), site: null, files: [{ path: 'x/1.jpg', same: '1.jpg' }] },
			],
		}
		expect(await reports.copies(await report('R-1'))).toMatchObject(expected)

		await sql`UPDATE site_cache SET file_cids = '{}' WHERE rkey = 'gallery'`
		const [purge] = await sql`INSERT INTO takedown_purges (did, rkey) VALUES (${ALICE}, 'gallery') RETURNING id`
		await sql`INSERT INTO takedown_purged_files (purge_id, path, cid) VALUES
			(${purge?.id}, '1.jpg', 'one'), (${purge?.id}, 'v.mp4', 'two'), (${purge?.id}, NULL, NULL)`
		expect(await reports.copies(await report('R-1'))).toMatchObject(expected)

		// A page counts as the picture only when the link names it.
		await receive(
			'R-2',
			'intimate',
			`sites.wisp.place/${ALICE}/second/1.jpg\nsites.wisp.place/${BOB}/mirror/index.html`,
			48,
		)
		expect((await reports.copies(await report('R-2'))).copies.map((copy) => copy.uri)).toEqual([
			siteUri(BOB, 'template'),
			siteUri(EVE, 'new'),
		])
	})

	test('a year after a report is closed it no longer says who sent it', async () => {
		for (const number of ['R-old', 'R-new', 'R-open']) await receive(number, 'intimate', 'a.example', 48)
		await reports.close('R-old', 'removed', 'gone', MOD)
		await reports.close('R-new', 'removed', 'gone', MOD)
		await sql`UPDATE moderation_reports SET created_at = now() - interval '3 years'`
		await sql`UPDATE moderation_reports SET closed_at = now() - interval '366 days' WHERE number = 'R-old'`
		await sql`UPDATE moderation_reports SET closed_at = now() - interval '364 days' WHERE number = 'R-new'`
		await reports.forgetReporters()
		expect(await report('R-old')).toMatchObject({
			contact: '',
			signature: '',
			links: ['a.example'],
			closed: { note: 'gone' },
		})
		for (const number of ['R-new', 'R-open'])
			expect(await report(number)).toMatchObject({ contact: 'ada@example.com', signature: 'Ada' })
	})

	test('mail is due once, most urgent first, within the hourly share, and not for what is closed', async () => {
		await receive('R-other', 'other', 'a.example')
		await receive('R-soon', 'intimate', 'a.example', 2)
		await receive('R-closed', 'intimate', 'a.example', 1)
		await reports.close('R-closed', 'duplicate', '', MOD)
		expect((await reports.dueMail(5)).map((r) => r.number)).toEqual(['R-soon', 'R-other'])
		expect((await reports.dueMail(1)).map((r) => r.number)).toEqual(['R-soon'])
		expect(Object.keys((await reports.dueMail(1))[0]!).sort()).toEqual([
			'attempts',
			'deadlineAt',
			'kind',
			'links',
			'number',
		])

		expect(await Promise.all([reports.claimMail('R-soon'), reports.claimMail('R-soon')])).toContain(false)
		expect(await reports.claimMail('R-soon')).toBe(false)
		// A try of ours that failed before its claim must not put back what another one is sending.
		await reports.mailRefused('R-soon', 'waiting', 0)
		expect((await report('R-soon')).mail.state).toBe('sending')
		expect((await reports.dueMail(2)).map((r) => r.number)).toEqual(['R-other'])
		expect(await reports.dueMail(1)).toEqual([])
		await reports.mailRefused('R-soon', 'sending', 60)
		expect((await reports.dueMail(5)).map((r) => r.number)).toEqual(['R-other'])
		await sql`UPDATE moderation_reports SET mail_after = now()`
		expect((await reports.dueMail(5))[0]).toMatchObject({ number: 'R-soon', attempts: 1 })

		// The labeler stopped right after handing it over: nobody knows, so it is not sent again.
		await reports.claimMail('R-soon')
		await sql`UPDATE moderation_reports SET mail_at = now() - interval '1 hour' WHERE number = 'R-soon'`
		expect((await reports.dueMail(5)).map((r) => r.number)).toEqual(['R-other'])
		expect((await report('R-soon')).mail.state).toBe('unsure')
	})

	describe('api', () => {
		type Body = Record<string, unknown>
		const api = () =>
			createModerationApi({
				store,
				reports,
				auth: {
					moderator: async (req) => (req.headers.get('cookie') === 'mod' ? MOD : null),
					handle: async () => 'mod.test',
				},
				labeler: createLabeler({
					did: LABELER,
					keypair,
					store: createPostgresLabelStore(sql, LABELER),
					values: DEFAULT_LABEL_VALUES,
					adminToken: 'x'.repeat(32),
				}),
				apiToken: TOKEN,
			})
		const asMod = { cookie: 'mod' }
		const asToken = { authorization: `Bearer ${TOKEN}` }
		const get = (
			handler: (req: Request) => Promise<Response>,
			headers: Record<string, string>,
			query = '',
			params = {},
		) => handler(Object.assign(new Request(`https://moderation.test/${query}`, { headers }), { params }))
		const post = (handler: (req: Request) => Promise<Response>, body: Body, headers: Record<string, string> = asMod) =>
			handler(
				new Request('https://moderation.test/', {
					method: 'POST',
					headers: { ...headers, 'content-type': 'application/json' },
					body: JSON.stringify(body),
				}),
			)

		test('only a signed-in moderator reaches a report', async () => {
			for (const kind of REPORT_KINDS) await receive(`R-${kind}`, kind, 'a.example')
			const a = api()
			const params = { number: 'R-intimate' }
			for (const headers of [{}, asToken]) {
				expect((await get(a['/api/reports'].GET, headers)).status).toBe(401)
				expect((await get(a['/api/reports/:number'].GET, headers, '', params)).status).toBe(401)
				expect((await get(a['/api/reports/:number/copies'].GET, headers, '', params)).status).toBe(401)
				for (const path of ['/api/report/close', '/api/report/hold', '/api/report/cybertip'] as const)
					expect((await post(a[path].POST, { number: 'R-child', outcome: null, id: '' }, headers)).status).toBe(401)
			}
			const listed = await get(a['/api/reports'].GET, asMod)
			expect(listed.headers.get('cache-control')).toBe('no-store')
			expect((await listed.json()).items).toHaveLength(REPORT_KINDS.length)
		})

		test('a report closes with an outcome and can be opened again', async () => {
			await receive('R-1', 'scam', 'a.example')
			const a = api()
			expect((await post(a['/api/report/close'].POST, { number: 'R-1', outcome: 'whatever' })).status).toBe(400)
			expect((await post(a['/api/report/close'].POST, { number: 'R-2', outcome: 'removed' })).status).toBe(404)
			const closed = await post(a['/api/report/close'].POST, { number: 'R-1', outcome: 'left-up', note: 'is fine' })
			expect((await closed.json()).report.closed).toMatchObject({ outcome: 'left-up', note: 'is fine', by: MOD })
			expect((await reports.list('open', null, 10)).items).toEqual([])
			const open = await post(a['/api/report/close'].POST, { number: 'R-1', outcome: null })
			expect((await open.json()).report.closed).toBeNull()
		})

		test('a child report seals its site everywhere, and its one button keeps and hides everything', async () => {
			await sql`INSERT INTO domains VALUES ('eve.wisp.place', ${EVE}, 'x')`
			await publish(EVE, 'x', { '1.jpg': 'one' })
			await sql`UPDATE moderation_sites SET title = 'the title', excerpt = 'the text', outbound = ARRAY['out.example']`
			const site = siteUri(EVE, 'x')
			expect((await store.nextPending())?.uri).toBe(site)
			await receive('R-1', 'child', 'https://eve.wisp.place/1.jpg')
			const a = api()

			// Nothing that fetches gets to it, and nothing that shows it has an address to load.
			expect(await store.nextPending()).toBeNull()
			const queue = async (headers: Record<string, string>) =>
				(await (await get(a['/api/queue'].GET, headers, '?view=recent')).json()).items[0]
			const shown = { url: '', domains: [], title: '', excerpt: '', outbound: [], triage: null }
			expect(await queue(asMod)).toMatchObject({ uri: site, sealed: true, ...shown })
			expect(await queue(asToken)).not.toHaveProperty('sealed')
			expect((await report('R-1')).sites[0]).toMatchObject({ sealed: true, ...shown })

			expect((await post(a['/api/report/hold'].POST, { number: 'R-1', subject: ALICE })).status).toBe(400)
			const held = await (await post(a['/api/report/hold'].POST, { number: 'R-1', subject: site })).json()
			expect(held.purges).toBe(0)
			expect(held.report.held).toEqual([site])
			expect(held.report.sites[0].labels.map((label: { val: string }) => label.val)).toEqual(['!takedown', CSAM])
			const labels = await sql`SELECT uri, val, note FROM labeler_labels`
			expect(labels.map((row) => ({ ...row }))).toEqual([{ uri: site, val: '!takedown', note: '' }])
			expect((await store.events(null, 10)).items[0]?.data).toEqual({ val: '!takedown', neg: false, note: '' })
			const lift = await post(a['/api/label'].POST, { uri: site, val: '!takedown', neg: true })
			expect(lift.status).toBe(409)

			const close = () => post(a['/api/report/close'].POST, { number: 'R-1', outcome: 'removed' })
			expect((await close()).status).toBe(409)
			expect((await post(a['/api/report/cybertip'].POST, { number: 'R-1', id: '<b>' })).status).toBe(400)
			await post(a['/api/report/cybertip'].POST, { number: 'R-1', id: ' 123456789 ' })
			expect((await (await close()).json()).report).toMatchObject({
				cybertipId: '123456789',
				closed: { outcome: 'removed' },
			})
			expect(await queue(asMod)).toMatchObject({ sealed: true })
		})

		test('a child report with nothing to it lifts the seal, and no other report places a hold', async () => {
			await publish(EVE, 'x', {})
			await receive('R-1', 'child', `sites.wisp.place/${EVE}/x/`)
			await receive('R-2', 'intimate', `sites.wisp.place/${EVE}/x/`, 48)
			const a = api()
			const hold = await post(a['/api/report/hold'].POST, { number: 'R-2', subject: siteUri(EVE, 'x') })
			expect(hold.status).toBe(400)
			expect((await report('R-2')).sites[0]?.sealed).toBe(true)
			await post(a['/api/report/close'].POST, { number: 'R-1', outcome: 'left-up' })
			expect((await report('R-2')).sites[0]?.sealed).toBeUndefined()
			expect((await store.nextPending())?.uri).toBe(siteUri(EVE, 'x'))
		})
	})
})
