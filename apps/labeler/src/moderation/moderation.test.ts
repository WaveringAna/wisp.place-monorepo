import { afterAll, beforeAll, beforeEach, describe, expect, test } from 'bun:test'
import { Secp256k1Keypair } from '@atproto/crypto'
import { DELETED_SITE_RECORD_CID } from '@wispplace/constants'
import type postgres from 'postgres'
import { DEFAULT_LABEL_VALUES } from '../config'
import { NCII } from '../reasons'
import { createLabeler } from '../server'
import { createPostgresLabelStore } from '../store'
import { createModerationApi, subjectDid } from './api'
import { createReportStore } from './reports'
import { readFile } from './site-files'
import { createModerationStore, decodeCursor, encodeCursor, siteUri } from './store'
import { createSiteSync, readPublished, siteUrl } from './sync'
import { openTestSchema } from './testing'
import { createTriageWorker } from './triage'

const LABELER = 'did:plc:labelerlabelerlabelerlab'
const ALICE = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa'
const BOB = 'did:plc:bbbbbbbbbbbbbbbbbbbbbbbb'
const MOD = 'did:plc:mmmmmmmmmmmmmmmmmmmmmmmm'
const TOKEN = 'briefing-token-briefing-token-briefing-token'

describe('pure helpers', () => {
	test('subjectDid accepts account DIDs and site record URIs only', () => {
		expect(subjectDid(ALICE)).toBe(ALICE)
		expect(subjectDid(siteUri(ALICE, 'shop'))).toBe(ALICE)
		expect(subjectDid(`at://${ALICE}/app.bsky.feed.post/x`)).toBeNull()
		expect(subjectDid('did:plc:short')).toBeNull()
	})

	test('queue cursors round-trip and reject junk', () => {
		const c = encodeCursor('2026-10-16T12:00:00.000Z', siteUri(ALICE, 'a|b'))
		expect(decodeCursor(c)).toEqual({ updated: '2026-10-16T12:00:00.000Z', uri: `at://${ALICE}/place.wisp.fs/a` })
		expect(decodeCursor('nonsense')).toBeNull()
	})

	test('readFile pulls the title, outbound hosts and visible text', () => {
		const html =
			'<html><head><title>Hi &amp; bye</title><style>x{}</style></head><body><script>evil()</script><h1>Cheap  pills</h1><a href="https://spam.example/x">buy</a><a href="/local">l</a></body></html>'
		const page = readFile(
			{ path: '/', status: 200, contentType: 'text/html', body: html, bytes: html.length, truncated: false },
			'sites.wisp.place',
			3000,
		)
		expect(page.title).toBe('Hi & bye')
		expect(page.hosts).toEqual(['spam.example'])
		expect(page.text).toBe('Cheap pills buy l')
	})

	test('siteUrl prefers a verified custom domain, then a wisp subdomain, then the shared host', () => {
		const base = { did: ALICE, rkey: 'shop', recordCid: 'c', updatedAt: 1, absent: false, files: 1 }
		expect(
			siteUrl({ ...base, custom: ['shop.example'], subdomains: ['alice.wisp.place'] }, 'alice', 'sites.wisp.place'),
		).toBe('https://shop.example/')
		expect(siteUrl({ ...base, custom: [], subdomains: ['alice.wisp.place'] }, 'alice', 'sites.wisp.place')).toBe(
			'https://alice.wisp.place/',
		)
		expect(siteUrl({ ...base, custom: [], subdomains: [] }, 'alice.bsky.social', 'sites.wisp.place')).toBe(
			'https://sites.wisp.place/alice.bsky.social/shop/',
		)
	})
})

// The queue's real behaviour lives in SQL, so it is tested against postgres:
//   WISP_TEST_DATABASE_URL=postgres://postgres@127.0.0.1:5432/test bun test apps/labeler/src/moderation
const url = process.env.WISP_TEST_DATABASE_URL
const suite = url ? describe : describe.skip

suite('moderation (postgres)', () => {
	let database: Awaited<ReturnType<typeof openTestSchema>>
	let sql: postgres.Sql
	let store: ReturnType<typeof createModerationStore>

	beforeAll(async () => {
		database = await openTestSchema(url as string)
		sql = database.sql
		store = createModerationStore(sql, LABELER)
	})
	afterAll(() => database.close())
	beforeEach(() => database.empty())

	const publish = (
		did: string,
		rkey: string,
		cid: string,
		at: number,
		files: Record<string, string> = { 'index.html': 'x' },
	) => sql`
		INSERT INTO site_cache (did, rkey, record_cid, file_cids, updated_at) VALUES (${did}, ${rkey}, ${cid}, ${sql.json(files)}, ${at})
		ON CONFLICT (did, rkey) DO UPDATE SET record_cid = EXCLUDED.record_cid, updated_at = EXCLUDED.updated_at`
	const sync = () => createSiteSync({ sql, store, resolveHandle: async (did) => (did === ALICE ? 'alice.test' : null) })
	const label = (uri: string, val: string, neg = false) => sql`
		INSERT INTO labeler_labels (src, uri, val, neg, cts, sig)
		VALUES (${LABELER}, ${uri}, ${val}, ${neg}, ${new Date().toISOString()}, ${new Uint8Array(64)})`
	const page = (html: string, status = 200) => (async () => new Response(html, { status })) as unknown as typeof fetch
	const worker = (flag: boolean, fetchImpl: typeof fetch) =>
		createTriageWorker({
			store,
			model: 'test-model',
			fetchImpl,
			classify: async () => ({
				flag,
				category: flag ? 'spam' : 'none',
				reason: flag ? 'doorway' : 'fine',
				confidence: 0.9,
			}),
		})

	test('sync picks up sites with their domains, and only a new record version counts as new', async () => {
		await publish(ALICE, 'shop', 'cid1', 1000)
		await publish(BOB, 'home', 'cid2', 1000)
		await sql`INSERT INTO domains VALUES ('alice.wisp.place', ${ALICE}, 'shop')`
		await sql`INSERT INTO custom_domains VALUES ('h', 'shop.example', ${ALICE}, 'shop', true)`
		await sync().syncAll()
		const alice = await store.site(siteUri(ALICE, 'shop'))
		expect(alice).toMatchObject({ handle: 'alice.test', url: 'https://shop.example/', state: 'pending', files: 1 })
		expect(alice?.domains).toEqual(['shop.example', 'alice.wisp.place'])
		expect((await store.site(siteUri(BOB, 'home')))?.url).toBe(`https://sites.wisp.place/${BOB}/home/`)

		await worker(false, page('<title>t</title><p>hello</p>')).drain()
		await publish(ALICE, 'shop', 'cid1', 2000) // re-cached, same record
		await sync().syncAll()
		expect((await store.site(siteUri(ALICE, 'shop')))?.state).toBe('clear')
		await publish(ALICE, 'shop', 'cid3', 3000) // a new version
		await sync().syncAll()
		expect(await store.site(siteUri(ALICE, 'shop'))).toMatchObject({ state: 'pending', triage: null })
		const seen = (await store.events(null, 50)).items.filter((e) => e.kind === 'seen')
		expect(seen.map((e) => e.subject).sort()).toEqual(
			[siteUri(ALICE, 'shop'), siteUri(ALICE, 'shop'), siteUri(BOB, 'home')].sort(),
		)
	})

	test('the empty row a purge leaves keeps what was known of a taken-down site', async () => {
		await publish(ALICE, 'shop', 'cid1', 1000)
		await sync().syncAll()
		await worker(true, page('<title>Casino</title><p>casino</p>')).drain()
		await label(siteUri(ALICE, 'shop'), '!takedown')
		await publish(ALICE, 'shop', DELETED_SITE_RECORD_CID, 2000)
		await sync().syncAll()
		expect(await store.site(siteUri(ALICE, 'shop'))).toMatchObject({ title: 'Casino', state: 'flagged' })
		await label(siteUri(ALICE, 'shop'), '!takedown', true)
		await publish(ALICE, 'shop', 'cid1', 3000)
		await sync().syncAll()
		expect((await store.site(siteUri(ALICE, 'shop')))?.state).toBe('flagged')
	})

	test('a site that lands in a second the sync has already read is still seen', async () => {
		const now = Math.floor(Date.now() / 1000)
		await publish(BOB, 'home', 'cid1', now)
		await sync().syncAll()
		await publish(ALICE, 'shop', 'cid2', now) // same second, sorts before BOB
		await sync().syncAll()
		expect((await store.queue('recent', null, 10)).items).toEqual([])
		await sql`UPDATE site_cache SET updated_at = updated_at - 60`
		await sync().syncAll()
		const uris = (await store.queue('recent', null, 10)).items.map((s) => s.uri)
		expect(uris.sort()).toEqual([siteUri(ALICE, 'shop'), siteUri(BOB, 'home')])
	})

	test('a batch boundary inside one second neither skips nor repeats sites', async () => {
		for (const r of ['a', 'b', 'c', 'd', 'e']) await publish(ALICE, r, `cid-${r}`, 5000)
		const first = await readPublished(sql, { updatedAt: 0, did: '', rkey: '' }, 2)
		const last = first[first.length - 1]
		if (!last) throw new Error('empty batch')
		const rest = await readPublished(sql, { updatedAt: last.updatedAt, did: last.did, rkey: last.rkey }, 10)
		expect([...first, ...rest].map((s) => s.rkey)).toEqual(['a', 'b', 'c', 'd', 'e'])
	})

	test('triage flags into the queue; a verdict clears it until the next version; a takedown removes it', async () => {
		await publish(ALICE, 'shop', 'cid1', Math.floor(Date.now() / 1000) - 60)
		await sync().syncAll()
		await worker(
			true,
			page('<title>Casino</title><p>best casino bonus</p><a href="https://casino.example">go</a>'),
		).drain()
		let flagged = await store.queue('flagged', null, 10)
		expect(flagged.items.map((s) => s.uri)).toEqual([siteUri(ALICE, 'shop')])
		expect(flagged.items[0]).toMatchObject({
			title: 'Casino',
			outbound: ['casino.example'],
			triage: { flag: true, category: 'spam', model: 'test-model' },
		})
		expect(await store.counts()).toMatchObject({ flagged: 1, pending: 0, recent: 1, reviewed: 0 })

		await store.setVerdict(ALICE, 'fine', 'their own casino game', MOD)
		expect((await store.queue('flagged', null, 10)).items).toEqual([])
		const reviewed = (await store.queue('reviewed', null, 10)).items[0]
		expect(reviewed?.verdict).toMatchObject({ value: 'fine', scope: 'account', by: MOD })
		expect(reviewed?.state).toBe('reviewed')

		// published after the verdict
		await sql`UPDATE moderation_verdicts SET at = at - interval '5 minutes'`
		await publish(ALICE, 'shop', 'cid2', Math.floor(Date.now() / 1000) - 60)
		await sync().syncAll()
		await worker(true, page('<p>now with more casino</p>')).drain()
		flagged = await store.queue('flagged', null, 10)
		expect(flagged.items[0]?.verdict?.value).toBe('fine') // shown for context, but no longer covering
		await label(ALICE, '!takedown')
		expect((await store.queue('flagged', null, 10)).items).toEqual([])
		expect((await store.site(siteUri(ALICE, 'shop')))?.labels.map((l) => l.val)).toEqual(['!takedown'])
		await label(ALICE, '!takedown', true)
		expect((await store.site(siteUri(ALICE, 'shop')))?.labels).toEqual([])
	})

	test('a site that does not answer is retried, then cleared with the statuses as the reason', async () => {
		await publish(BOB, 'gone', 'cid1', 1000)
		await sync().syncAll()
		const w = worker(true, page('', 503))
		expect(await w.step()).toBe(true)
		expect((await store.site(siteUri(BOB, 'gone')))?.state).toBe('pending')
		for (let i = 0; i < 3; i++) {
			await sql`UPDATE moderation_sites SET triage_after = now()`
			await w.step()
		}
		expect(await store.site(siteUri(BOB, 'gone'))).toMatchObject({
			state: 'clear',
			triage: { reason: 'no file answered: / 503, index.html 503', model: 'none' },
		})
	})

	test('triage reads every manifest path, so a root 404 does not hide a nested page', async () => {
		// file_cids as the firehose writes it after expanding subfs: `docs` came from a
		// non-flat subfs record, `secure/` from a flat one merged into the root.
		await publish(BOB, 'mail', 'cid1', 1000, {
			'docs/guide.html': 'a',
			'docs/parts/verify/login.html': 'b',
			'secure/app.js': 'c',
			'favicon.ico': 'd',
		})
		await sync().syncAll()
		const next = await store.nextPending()
		expect(next?.paths).toEqual(['docs/guide.html', 'docs/parts/verify/login.html', 'favicon.ico', 'secure/app.js'])
		const base = `https://sites.wisp.place/${BOB}/mail/`
		const fetched: string[] = []
		const fetchImpl = (async (input: string | URL) => {
			const path = String(input).slice(base.length)
			fetched.push(path)
			if (path === 'docs/parts/verify/login.html')
				return new Response(
					'<title>Bank login</title><form action="https://collect.example/p" method="post"><input name="user"><input type="password" name="pw"></form>',
				)
			if (path === 'docs/guide.html') return new Response('<p>a guide</p>')
			return new Response('', { status: 404 })
		}) as unknown as typeof fetch
		let description = ''
		await createTriageWorker({
			store,
			model: 'test-model',
			fetchImpl,
			classify: async (d) => {
				description = d
				return { flag: true, category: 'phishing', reason: 'bank login posting off-site', confidence: 0.9, files: [] }
			},
		}).drain()
		expect(fetched.sort()).toEqual(['', 'docs/guide.html', 'docs/parts/verify/login.html', 'secure/app.js'])
		expect(description).toContain('== docs/parts/verify/login.html')
		expect(description).toContain('Form: post to https://collect.example/p; inputs user:text, pw:password')
		expect(await store.site(siteUri(BOB, 'mail'))).toMatchObject({
			state: 'flagged',
			title: 'Bank login',
			triage: {
				flag: true,
				reason: 'docs/parts/verify/login.html: bank login posting off-site',
				files: ['docs/parts/verify/login.html'],
			},
		})
	})

	test('queue pages by publish time with a cursor', async () => {
		for (let i = 0; i < 5; i++) await publish(ALICE, `s${i}`, `c${i}`, 1000 + i)
		await sync().syncAll()
		const one = await store.queue('pending', null, 2)
		const two = await store.queue('pending', one.cursor, 2)
		const three = await store.queue('pending', two.cursor, 2)
		expect([...one.items, ...two.items, ...three.items].map((s) => s.rkey)).toEqual(['s4', 's3', 's2', 's1', 's0'])
		expect(three.cursor).toBeNull()
	})

	describe('api', () => {
		const api = async () =>
			createModerationApi({
				store,
				reports: createReportStore(sql, store),
				auth: {
					moderator: async (req) => (req.headers.get('cookie') === 'mod' ? MOD : null),
					handle: async () => 'mod.test',
				},
				labeler: createLabeler({
					did: LABELER,
					keypair: await Secp256k1Keypair.create(),
					store: createPostgresLabelStore(sql, LABELER),
					values: DEFAULT_LABEL_VALUES,
					adminToken: 'x'.repeat(32),
				}),
				apiToken: TOKEN,
			})
		const call = (handler: (req: Request) => Promise<Response>, path: string, init: RequestInit = {}) =>
			handler(new Request(`https://moderation.test${path}`, init))
		const asMod = { cookie: 'mod' }
		const jsonPost = (body: unknown, headers: Record<string, string>) => ({
			method: 'POST',
			headers: { ...headers, 'content-type': 'application/json' },
			body: JSON.stringify(body),
		})

		test('only a moderator or the briefing token gets in, and the token cannot label', async () => {
			const a = await api()
			expect((await call(a['/api/queue'].GET, '/api/queue')).status).toBe(401)
			expect(
				(await call(a['/api/queue'].GET, '/api/queue', { headers: { authorization: `Bearer ${TOKEN}` } })).status,
			).toBe(200)
			expect((await call(a['/api/me'].GET, '/api/me', { headers: { authorization: `Bearer ${TOKEN}` } })).status).toBe(
				401,
			)
			expect(await (await call(a['/api/me'].GET, '/api/me', { headers: asMod })).json()).toEqual({
				did: MOD,
				handle: 'mod.test',
			})
			const tokenLabel = await call(
				a['/api/label'].POST,
				'/api/label',
				jsonPost({ uri: ALICE, val: '!takedown', neg: false }, { authorization: `Bearer ${TOKEN}` }),
			)
			expect(tokenLabel.status).toBe(401)
			const form = await call(a['/api/verdict'].POST, '/api/verdict', {
				method: 'POST',
				headers: { ...asMod, 'content-type': 'application/x-www-form-urlencoded' },
				body: 'uri=x',
			})
			expect(form.status).toBe(415)
		})

		const site = siteUri(ALICE, 'shop')
		const sendLabel = (a: Awaited<ReturnType<typeof api>>, body: Record<string, unknown>) =>
			call(a['/api/label'].POST, '/api/label', jsonPost(body, asMod))
		const publicLabels = async () =>
			(await sql`SELECT uri, val, neg, note FROM labeler_labels ORDER BY seq`).map((row) => ({ ...row }))

		test('a label the labeler refuses is answered with its reason and not logged', async () => {
			const a = await api()
			await sql`INSERT INTO moderation_holds (subject) VALUES (${ALICE})`
			const res = await sendLabel(a, { uri: ALICE, val: '!takedown', neg: true })
			expect(res.status).toBe(409)
			expect(await res.json()).toEqual({ error: 'the takedown of this subject cannot be changed' })
			expect((await store.events(null, 10)).items).toEqual([])
		})

		test('a takedown has to say why, and a public reason is a label that is lifted with it', async () => {
			const a = await api()
			expect((await sendLabel(a, { uri: site, val: '!takedown', neg: false })).status).toBe(400)
			expect((await sendLabel(a, { uri: site, val: '!takedown', neg: false, reason: 'porn' })).status).toBe(400)
			expect(await publicLabels()).toEqual([])

			const down = await sendLabel(a, {
				uri: site,
				val: '!takedown',
				neg: false,
				reason: 'phishing',
				note: 'fake bank',
			})
			expect((await down.json()).labels.map((l: { val: string }) => l.val).sort()).toEqual(['!takedown', 'phishing'])
			expect(await publicLabels()).toEqual([
				{ uri: site, val: '!takedown', neg: false, note: 'fake bank' },
				{ uri: site, val: 'phishing', neg: false, note: 'fake bank' },
			])
			const up = await sendLabel(a, { uri: site, val: '!takedown', neg: true })
			expect(await up.json()).toEqual({ labels: [] })
			expect((await publicLabels()).slice(2).map((row) => [row.val, row.neg])).toEqual([
				['!takedown', true],
				['phishing', true],
			])
		})

		test('a private reason reaches a moderator and nobody else, neither as a label nor as a note', async () => {
			await publish(ALICE, 'shop', 'cid1', 1000)
			await sync().syncAll()
			const a = await api()
			const down = await sendLabel(a, { uri: site, val: '!takedown', neg: false, reason: NCII, note: 'her ex made it' })
			expect((await down.json()).labels).toEqual([
				{ uri: site, val: '!takedown', cts: expect.any(String) },
				{ uri: site, val: NCII, cts: expect.any(String), private: true },
			])
			expect(await publicLabels()).toEqual([{ uri: site, val: '!takedown', neg: false, note: '' }])

			const asToken = { authorization: `Bearer ${TOKEN}` }
			const read = async (headers: Record<string, string>) => {
				const account = Object.assign(new Request(`https://moderation.test/`, { headers }), { params: { did: ALICE } })
				return JSON.stringify([
					await (await call(a['/api/queue'].GET, '/api/queue?view=recent', { headers })).json(),
					await (await call(a['/api/search'].GET, '/api/search?q=alice', { headers })).json(),
					await (await call(a['/api/events'].GET, '/api/events', { headers })).json(),
					await (await a['/api/account/:did'].GET(account)).json(),
				])
			}
			expect(await read(asMod)).toContain(NCII)
			const briefing = await read(asToken)
			expect(briefing).toContain('!takedown')
			for (const secret of ['ozone', 'NCII', 'her ex made it', 'private', 'sealed'])
				expect(briefing).not.toContain(secret)

			expect(await (await sendLabel(a, { uri: site, val: '!takedown', neg: true, note: 'she asked' })).json()).toEqual({
				labels: [],
			})
			expect((await publicLabels()).map((row) => row.note)).toEqual(['', ''])
			expect(await read(asToken)).not.toContain('she asked')
			const [kept] = await sql`SELECT reason, note, moderator, lifted_note FROM moderation_reasons`
			expect({ ...kept }).toEqual({ reason: NCII, note: 'her ex made it', moderator: MOD, lifted_note: 'she asked' })
		})

		test('a verdict returns the updated site; a label is signed, logged and returned', async () => {
			await publish(ALICE, 'shop', 'cid1', 1000)
			await sync().syncAll()
			const a = await api()
			const verdict = await call(
				a['/api/verdict'].POST,
				'/api/verdict',
				jsonPost({ uri: siteUri(ALICE, 'shop'), verdict: 'spam', note: 'doorway' }, asMod),
			)
			expect((await verdict.json()).site).toMatchObject({
				state: 'reviewed',
				verdict: { value: 'spam', note: 'doorway', scope: 'site', by: MOD },
			})
			const bad = await call(
				a['/api/verdict'].POST,
				'/api/verdict',
				jsonPost({ uri: siteUri(ALICE, 'shop'), verdict: 'evil' }, asMod),
			)
			expect(bad.status).toBe(400)

			const res = await call(
				a['/api/label'].POST,
				'/api/label',
				jsonPost({ uri: site, val: '!takedown', neg: false, reason: 'spam', note: 'doorway' }, asMod),
			)
			expect((await res.json()).labels.map((l: { val: string }) => l.val).sort()).toEqual(['!takedown', 'spam'])
			const [logged, before] = (await store.events(null, 10, ALICE)).items
			expect(logged).toMatchObject({ kind: 'label', actor: MOD, data: { reason: 'spam', note: 'doorway' } })
			expect(before).toMatchObject({ kind: 'verdict', actor: MOD })
		})
	})
})
