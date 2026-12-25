// Run from the repo root inside the disposable parity network, never against a live database.
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import { runDatabaseMigrations } from '../../apps/main-app/src/lib/migrations.ts'
import { LABELER_SCHEMA_STATEMENTS } from '../../packages/@wispplace/database/src/labeler-schema.ts'
import { buildPrivateStorageKey } from '../../packages/@wispplace/private-sites/src/site-id.ts'
import { generateShareToken } from '../../packages/@wispplace/private-sites/src/token.ts'
import { config, did, fixture, fs, settings, site } from './relay.mjs'

const scenario = process.argv[2] ?? 'transcript'
assert(['transcript', 'handover', 'recovery', 'fenced', 'republish'].includes(scenario))
const run = crypto.randomUUID().replaceAll('-', '')
const tmp = mkdtempSync('/tmp/wisp-parity-')
const admin = new Bun.SQL('postgres://postgres@pg/postgres')
const name = `parity_${run}`
await admin.unsafe(`create database ${name}`)
const database = `postgres://postgres@pg/${name}`
const db = new Bun.SQL(database)
let waiting = false
let release
const held = new Promise((resolve) => {
	release = resolve
})
const relay = await fixture({
	recovery: scenario === 'recovery',
	holdSite:
		scenario === 'fenced'
			? () => {
					waiting = true
					return held
				}
			: undefined,
	holdBlob:
		scenario === 'republish'
			? async (body) => {
					if (body?.toString() !== '/move / 302\n') return
					waiting = true
					await held
				}
			: undefined,
})
const local = 'http://127.0.0.1'
const env = {
	PATH: process.env.PATH,
	HOME: tmp,
	CACHE_DIR: tmp + '/cache',
	NODE_ENV: 'development',
	LOCAL_DEV: 'true',
	PORT: '3123',
	HEALTH_PORT: '3124',
	DATABASE_URL: database,
	REDIS_URL: 'redis://127.0.0.1:6379',
	WISP_REVALIDATE_STREAM: `repair:${run}`,
	WISP_CACHE_INVALIDATION_STREAM: `changes:${run}`,
	S3_BUCKET: 'parity-rust',
	S3_PREFIX: run + '/',
	PRIVATE_S3_PREFIX: run + '-private/',
	S3_ENDPOINT: local + ':9000',
	S3_FORCE_PATH_STYLE: 'true',
	S3_REGION: 'us-east-1',
	AWS_ACCESS_KEY_ID: 'wisp-test',
	AWS_SECRET_ACCESS_KEY: 'only-local-test',
	BASE_HOST: 'wisp.test',
	PREVIEW_HOST: 'preview.test',
	WISP_ALLOW_LOCALHOST_FETCH: '1',
	WISP_PLC_DIRECTORY_URL: relay.url,
	FIREHOSE_SOURCE_MODE: 'dev-pds',
	FIREHOSE_SERVICE: relay.url.replace('http:', 'ws:'),
	LEADER_ELECTION: 'false',
	TOKIO_WORKER_THREADS: '4',
}
const s3 = new Bun.S3Client({
	bucket: env.S3_BUCKET,
	endpoint: env.S3_ENDPOINT,
	region: env.S3_REGION,
	accessKeyId: env.AWS_ACCESS_KEY_ID,
	secretAccessKey: env.AWS_SECRET_ACCESS_KEY,
})
const children = []
const binaries = `${process.cwd()}/services-rs/target/release`
function start(service, options = {}) {
	const child = Bun.spawn([`${binaries}/${service}`], {
		env: { ...env, ...options },
		stdout: 'inherit',
		stderr: 'inherit',
	})
	children.push(child)
	return child
}
async function stop(child) {
	if (child.exitCode === null) child.kill('SIGTERM')
	const timer = setTimeout(() => child.kill('SIGKILL'), 15000)
	try {
		assert.equal(await child.exited, 0, 'unclean shutdown')
	} finally {
		clearTimeout(timer)
	}
}
async function until(label, check) {
	const deadline = Date.now() + 20000
	while (Date.now() < deadline) {
		if (children.some((c) => c.exitCode !== null)) throw Error(`service exited before ${label}`)
		if (await check()) return
		await Bun.sleep(40)
	}
	throw Error(`timeout waiting for ${label}`)
}
const host = 'demo.wisp.test'
const path = `/${did}/${site}`
async function get(route, extra = {}, domain = host, method = 'GET') {
	return fetch(local + ':3123' + route, {
		method,
		headers: { Host: domain, 'Accept-Encoding': 'identity', ...extra },
		redirect: 'manual',
		decompress: false,
		signal: AbortSignal.timeout(5000),
	})
}
const transcript = {}
async function check(route, extra = {}, domain = host, method = 'GET') {
	const response = await get(route, extra, domain, method)
	const body = Buffer.from(await response.arrayBuffer())
	const headers = Object.fromEntries(
		[...response.headers].filter(
			([k]) => !['date', 'connection', 'keep-alive', 'transfer-encoding', 'x-request-id'].includes(k),
		),
	)
	const key = `${method} ${domain}${route} ${JSON.stringify(extra)}`
	transcript[key] = {
		status: response.status,
		headers,
		body: body.length < 140 ? body.toString('base64') : Bun.SHA256.hash(body, 'hex'),
	}
	return response
}
async function projected(cid) {
	await until(
		'site ' + cid,
		async () => (await db`select record_cid from site_cache where did=${did} and rkey=${site}`)[0]?.record_cid === cid,
	)
}
async function status(port) {
	return fetch(`${local}:${port}/health`)
		.then((r) => r.json())
		.catch(() => null)
}
async function privateSite() {
	const id = 'bright-brook-fox-1234'
	const domain = `${id}.priv.wisp.test`
	const secure = { 'x-forwarded-proto': 'https' }
	const content = 'private bytes'
	const digest = Bun.SHA256.hash(content, 'hex')
	const { token, tokenHash, tokenPrefix } = generateShareToken()
	const key = env.PRIVATE_S3_PREFIX + buildPrivateStorageKey(id, 'index.html')
	await s3.write(key, content)
	await db`insert into private_sites(site_id,owner_did,name) values(${id},${did},'test')`
	await db`insert into private_site_files(site_id,path,size,mime_type,sha256) values(${id},'index.html',${content.length},'text/html',${digest})`
	await db`insert into private_site_shares(share_id,site_id,token_hash,token_prefix) values('example',${id},${tokenHash},${tokenPrefix})`
	await check('/', secure, domain)
	await check('/?k=bad', secure, domain)
	const exchange = await get(`/?k=${token}&x=1`, secure, domain)
	const set = exchange.headers.get('set-cookie')
	assert.ok(set?.startsWith('__Host-wsps='))
	assert.equal(exchange.headers.get('location'), '/?x=1')
	transcript.exchange = [exchange.status, set.slice(set.indexOf(';'))]
	const headers = { ...secure, cookie: set.split(';')[0] }
	for (const method of ['GET', 'HEAD']) {
		const res = await get('/', headers, domain, method)
		assert.equal(res.status, 200)
		assert.equal(await res.text(), method === 'GET' ? content : '')
		assert.match(res.headers.get('cache-control'), /no-store/)
		transcript['private ' + method] = [...res.headers].filter(
			([key]) => !['date', 'connection', 'keep-alive', 'transfer-encoding', 'x-request-id'].includes(key),
		)
	}
	await db`update private_site_shares set revoked_at=now() where site_id=${id}`
	const revoked = await get('/', headers, domain)
	assert.notEqual(await revoked.text(), content)
	transcript.revoked = revoked.status
}
async function handover() {
	const launch = (port) =>
		start('firehose', {
			HEALTH_PORT: String(port),
			LEADER_ELECTION: 'true',
			LEADER_POLL_INTERVAL_MS: '200',
			SUPERVISOR_REDIS_LEASE_KEY: `lease:${run}`,
			SUPERVISOR_REDIS_EPOCH_KEY: `epoch:${run}`,
			SUPERVISOR_ADVISORY_LOCK_KEY: run,
			FIREHOSE_SUPERVISOR_PATH: `${binaries}/firehose-supervisor`,
			FIREHOSE_WATCHDOG_PATH: `${binaries}/firehose-watchdog`,
		})
	const leader = launch(3124)
	await until('leader', relay.connected)
	const [cid] = await relay.deploy()
	await projected(cid)
	await until('ready', async () => (await status(3124))?.ready)
	launch(3125)
	await until('standby', async () => (await status(3125))?.readiness === 'standby')
	assert.deepEqual(relay.cursors, [0])
	await stop(leader)
	children.splice(children.indexOf(leader), 1)
	await until('takeover', async () => (await status(3125))?.leadership?.state === 'acquired' && relay.connected())
	assert.deepEqual(relay.cursors, [0, 1])
	const [next] = await relay.update()
	await projected(next)
	await until('successor ready', async () => (await status(3125))?.ready)
	console.log('handover resumed at', relay.cursors[1])
}
// Commits with no signing key become durable repairs. Then a cold range and whole 404 pages.
async function recover() {
	start('firehose')
	await until('relay connection', relay.connected)
	const [first, scid] = await relay.deploy()
	await projected(first)
	await until(
		'revalidated settings',
		async () =>
			(await db`select record_cid from site_settings_cache where did=${did} and rkey=${site}`)[0]?.record_cid === scid,
	)
	const redis = new Bun.RedisClient(env.REDIS_URL)
	try {
		const handoffs = async () => (await redis.send('XINFO', ['STREAM', env.WISP_REVALIDATE_STREAM]))['entries-added']
		assert.equal(await handoffs(), 2, 'both unverified hints require a durable handoff')
		const [next] = await relay.update()
		await projected(next)
		assert.equal(await handoffs(), 2, 'the verified update needed no repair')
	} finally {
		redis.close()
	}
	assert.deepEqual(relay.cursors, [0])
	await db`insert into domains(domain,did,rkey,sites_default) values(${host},${did},${site},true)`
	start('hosting')
	await until('hosting health', async () => (await status(3123))?.status === 'ok')
	const part = await get('/movie.bin', { range: 'bytes=-4' })
	assert.equal(part.status, 206)
	assert.equal(part.headers.get('x-cache-tier'), 'cold')
	assert.equal(part.headers.get('content-range'), 'bytes 2097148-2097151/2097152')
	assert.equal(await part.text(), 'tail')
	const page = await get('/404.html')
	const tag = page.headers.get('etag')
	assert.ok(tag)
	assert.equal(await page.text(), 'whole error page')
	for (const headers of [{ range: 'bytes=1-2' }, { range: 'bytes=500-' }, { 'if-none-match': tag }]) {
		const missing = await get('/missing', headers)
		assert.equal(missing.status, 404)
		assert.equal(missing.headers.get('content-range'), null)
		assert.equal(await missing.text(), 'whole error page')
	}
	console.log('Recovered both hints, processed next commit, served cold range and whole 404s')
}
// Two failed key lookups leave no revision to compare with the existing fence. The
// dead letter is deliberately absent. The next site must not wait for this one's PDS.
async function recoverFenced() {
	const redis = new Bun.RedisClient(env.REDIS_URL)
	const fence = `wisp:revalidate:quarantine:${encodeURIComponent(did)}/${site}`
	const due = `${env.WISP_REVALIDATE_STREAM}:fenced-reread:v1`
	const version = '3qnewrevision'
	try {
		await redis.set(fence, version)
		start('firehose')
		await until('relay connection', relay.connected)
		const [first] = await relay.deploy()
		await until('fenced reread', () => waiting)
		assert.equal(relay.failedLookups(), 2)
		assert.equal(await redis.send('ZCARD', [due]), 1)
		const [other] = await relay.shared()
		await until(
			'independent publication',
			async () =>
				(await db`select record_cid from site_cache where did=${did} and rkey='doc.v2'`)[0]?.record_cid === other,
		)
		assert.equal((await db`select 1 from site_cache where did=${did} and rkey=${site}`).length, 0)
		assert.equal(await redis.get(fence), version)
		release()
		await projected(first)
		await until('verified reread release', async () => (await redis.get(fence)) === null)
		assert.equal(await redis.send('ZCARD', [due]), 0)
		assert.equal(await redis.send('HLEN', [`${due}:state`]), 0)
		assert.deepEqual(relay.cursors, [0])
		console.log('Published another site during a fenced reread, then verified and released the original')
	} finally {
		release()
		await redis.del(fence)
		redis.close()
	}
}
// The deploy progress main-app reads: one record per manifest, and the edges that applied its update.
function deployProgress(redis) {
	const prefix = `${env.WISP_CACHE_INVALIDATION_STREAM}:deploy:v1`
	const begun = Date.now()
	async function expires(key) {
		const ttl = await redis.ttl(key)
		assert(ttl > 0 && ttl <= 3600, `${key} expires in ${ttl}`)
	}
	async function read(cid) {
		const key = `${prefix}:record:${did}/${site}/${cid}`
		const text = await redis.get(key)
		if (text === null) return null
		await expires(key)
		const record = JSON.parse(text)
		assert(Number.isSafeInteger(record.revision), text)
		// Equal milliseconds may be bumped to keep revisions increasing.
		assert(record.revision >= begun && record.revision <= Date.now() + 1000, text)
		return record
	}
	async function reach(cid, status, check = () => true) {
		let record
		await until(`${status} progress for ${cid}`, async () => {
			record = await read(cid)
			return record?.status === status && check(record)
		})
		return record
	}
	async function propagating(cid) {
		const record = await reach(cid, 'propagating')
		assert.match(record.token, /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/)
		assert.equal(record.filesCompleted, record.filesTotal)
		return record
	}
	const edges = ({ token }) => redis.smembers(`${prefix}:ack:${token}`)
	async function applied(record, edge) {
		await until(`${edge} acknowledgement`, async () => (await edges(record)).length > 0)
		assert.deepEqual(await edges(record), [edge])
		await expires(`${prefix}:ack:${record.token}`)
	}
	return { read, reach, propagating, edges, applied }
}
// The new page and its copy for the shared host are stored while the new redirects are held.
// Until the new version commits, warm and cold reads must all come from the old one, and its
// progress must stay short of propagating.
async function republish() {
	const edge = 'edge-a'
	const redis = new Bun.RedisClient(env.REDIS_URL)
	const progress = deployProgress(redis)
	start('firehose')
	await until('relay connection', relay.connected)
	const [first] = await relay.deploy()
	await projected(first)
	const initial = await progress.propagating(first)
	assert.deepEqual(await progress.edges(initial), [], 'no edge is running yet')
	const [other] = await relay.shared(2)
	await until(
		'second site',
		async () => (await db`select record_cid from site_cache where rkey='doc.v2'`)[0]?.record_cid === other,
	)
	// A wisp subdomain claim would redirect the shared path to the site's own address.
	await db`insert into custom_domains(id,domain,did,rkey,verified) values
		('0123456789abcdef','custom.test',${did},${site},true),
		('0000000000000001','move.test',${did},${site},true)`
	start('hosting', { WISP_EDGE_ID: edge })
	await until('hosting health', async () => (await status(3123))?.status === 'ok')
	// The update was published before this edge started, so only replay can deliver it.
	await progress.applied(initial, edge)
	const custom = (route) => get(route, {}, 'custom.test')
	const moved = async () => (await get('/', {}, 'move.test')).text()
	const shared = (route) => get(`${path}/${route}`, {}, 'sites.wisp.test')
	async function observe() {
		const [home, copy, move, sharedMove, inside, gone] = await Promise.all([
			custom('/'),
			shared(''),
			custom('/move'),
			shared('move'),
			custom('/inside'),
			custom('/gone.txt'),
		])
		await Promise.all([inside, gone, move, sharedMove].map((response) => response.body?.cancel()))
		return [
			await home.text(),
			await copy.text(),
			[move.status, move.headers.get('location')],
			[sharedMove.status, sharedMove.headers.get('location')],
			inside.status,
			gone.status,
		]
	}
	const page = (base, version) => `<a href="${base}/about">home ${version}</a>`
	const before = [page('', 1), page(path, 1), [301, '/about'], [301, `${path}/about`], 200, 200]
	const after = [page('', 3), page(path, 3), [302, '/'], [302, `${path}/`], 404, 404]
	try {
		// Leaves the shared page and gone.txt cold.
		await until('old version', async () => (await (await custom('/')).text()) === before[0])
		const redirect = await custom('/move')
		assert.equal(redirect.status, 301)
		await redirect.body?.cancel()
		assert.equal(await moved(), before[0])
		const [next] = await relay.update(3)
		await until('held redirects', () => waiting)
		const partial = await progress.reach(next, 'processing', (record) => record.filesCompleted > 0)
		assert(partial.filesCompleted < partial.filesTotal, 'the held file is not complete')
		const copy = s3.file(`${env.S3_PREFIX}${did}/${site}/.rewritten/index.html`)
		await until('new shared page in storage', async () => (await copy.text()) === after[1])
		const gone = await custom('/gone.txt')
		assert.equal(gone.status, 200)
		assert.equal(gone.headers.get('x-cache-tier'), 'cold')
		assert.equal(await gone.text(), 'gone')
		// Long enough for hosting to act on an early invalidation.
		for (let i = 0; i < 10; i++) {
			assert.deepEqual(await observe(), before)
			await Bun.sleep(50)
		}
		await db`update custom_domains set rkey='doc.v2' where domain='move.test'`
		await redis.send('XADD', [
			env.WISP_CACHE_INVALIDATION_STREAM,
			'*',
			'action',
			'domain',
			'domain',
			'move.test',
			'domainKind',
			'custom',
		])
		await until('domain reassignment', async () => (await moved()) === page('', 2))
		assert.equal((await db`select record_cid from site_cache where rkey=${site}`)[0].record_cid, first)
		const held = await progress.read(next)
		assert.equal(held.status, 'processing')
		assert.equal(held.token, undefined)
		assert.equal((await progress.read(first)).status, 'propagating', 'the served version is not superseded yet')
		release()
		await projected(next)
		const published = await progress.propagating(next)
		assert(published.revision > held.revision)
		assert.notEqual(published.token, initial.token)
		await progress.applied(published, edge)
		const superseded = await progress.reach(first, 'superseded')
		assert(superseded.revision > initial.revision)
		await until('new version', async () => Bun.deepEquals(await observe(), after))
		assert.equal(await moved(), page('', 2))
		console.log('Served the old version warm and cold until the new one committed, then acknowledged it')
	} finally {
		release()
		redis.close()
	}
}
async function exercise() {
	const fire = start('firehose')
	await until('relay connection', relay.connected)
	const begin = performance.now()
	const [cid, scid] = await relay.deploy()
	await projected(cid)
	await until(
		'settings',
		async () =>
			(await db`select record_cid from site_settings_cache where did=${did} and rkey=${site}`)[0]?.record_cid === scid,
	)
	console.log('initial sync ms', performance.now() - begin)
	transcript.site = (await db`select record_cid,file_cids,file_objects,cold_synced from site_cache`)[0]
	transcript.settings = (await db`select record_cid,directory_listing,clean_urls,headers from site_settings_cache`)[0]
	transcript.objects = await db`select key,refs,size from cas_objects order by key`
	assert.equal(transcript.site.file_cids['sub/a.txt']?.length, 59)
	await db`insert into domains(domain,did,rkey,sites_default) values(${host},${did},${site},true)`
	await db`insert into custom_domains(id,domain,did,rkey,verified) values('0123456789abcdef','custom.test',${did},${site},true)`
	const hosting = start('hosting')
	await until('hosting health', async () => (await status(3123))?.status === 'ok')
	await privateSite()
	assert.equal(await (await get('/')).text(), '<a href="/about">home 1</a>')
	assert.equal(await (await get('/sub/a.txt')).text(), 'nested')
	for (const route of [
		'/',
		'/about',
		'/about.html',
		'/about/',
		'/index.html',
		'/sub',
		'/sub/',
		'/sub/a.txt',
		'/theme.css',
		'/file.bin',
		'/caf%C3%A9.txt',
		'/move?x=1',
		'/inside',
		'/_redirects',
		'/missing',
		'/at://did:plc:a/',
		'/%FF',
		'/%00',
		'/%252f',
		'//',
		'/a//b',
		'/live',
	])
		await check(route)
	for (const domain of [
		'custom.test',
		'0123456789abcdef.dns.wisp.test',
		'unmapped.test',
		'demo--demo.sites.wisp.test',
		'priv.wisp.test',
		'bad.preview.test',
	])
		await check('/', {}, domain)
	for (const route of ['/', path, path + '/', path + '/theme.css?x=7', '/bad/id'])
		await check(route, { 'x-forwarded-proto': 'https' }, 'sites.wisp.test')
	for (const method of ['HEAD', 'OPTIONS', 'POST']) await check('/', {}, host, method)
	for (const range of ['bytes=0-3', 'bytes=-12', 'bytes=4-', 'bytes=100000-', 'bytes=1-2,5-7', 'nonsense'])
		await check('/file.bin', { range })
	for (const route of ['/', '/theme.css', '/about']) {
		const res = await check(route, { 'accept-encoding': 'gzip' })
		if (res.headers.has('etag')) await check(route, { 'if-none-match': res.headers.get('etag') })
	}
	const [doc] = await relay.shared()
	await until(
		'second site',
		async () => (await db`select record_cid from site_cache where rkey='doc.v2'`)[0]?.record_cid === doc,
	)
	await until(
		'second settings',
		async () => (await db`select record_cid from site_settings_cache where rkey='doc.v2'`)[0]?.record_cid === scid,
	)
	const shared = `/${did}/doc.v2/`
	for (const route of ['', 'about', 'theme.css', 'move', 'sub/', 'missing']) {
		const r = await check(shared + route, {}, 'sites.wisp.test')
		assert.ok(!r.headers.has('set-cookie'))
	}
	const html = await (await get(shared, {}, 'sites.wisp.test')).text()
	assert.ok(html.includes(`${shared}about`), html)
	await relay.commit([
		[fs, null, 'doc.v2'],
		[settings, null, 'doc.v2'],
	])
	await until(
		'second tombstone',
		async () => (await db`select record_cid from site_cache where rkey='doc.v2'`)[0]?.record_cid === 'wisp:deleted:v1',
	)
	relay.gets.length = 0
	const [next] = await relay.update()
	await projected(next)
	await until('fresh HTML', async () => (await (await get('/')).text()).includes('home 2'))
	assert.equal((await get('/gone.txt')).status, 404)
	transcript.delta = relay.gets.slice().sort()
	transcript.refs = await db`select key,refs from cas_objects order by key`
	const [spa] = await relay.commit([[settings, { ...config, directoryListing: false, spaMode: 'index.html' }]])
	await until('SPA settings', async () => (await db`select record_cid from site_settings_cache`)[0]?.record_cid === spa)
	await until('SPA fallback', async () => (await (await get('/nonexistent')).text()).includes('home 2'))
	await check('/nonexistent')
	await relay.commit([
		[settings, null],
		[fs, null],
	])
	await projected('wisp:deleted:v1')
	await until('tombstone', async () => (await get('/')).status === 404)
	assert.equal((await db`select * from site_settings_cache`).length, 0)
	assert.equal((await db`select key from cas_objects where refs<>0`).length, 0)
	await check('/gone.txt')
	await until('all operations settled', async () => {
		const h = await status(3124)
		return (
			h?.ready &&
			h.firehose.activeHandlers === 0 &&
			h.firehose.queueSize === 0 &&
			h.firehose.replay.lastAcceptedSequence === 6
		)
	})
	const { firehose, revalidation, ...health } = await status(3124)
	transcript.health = {
		...health,
		revalidation,
		pending: firehose.pendingCursorEvents,
		connected: firehose.connected,
		ready: firehose.ready,
		replay: firehose.replay.status,
		hosting: (await status(3123)).status,
	}
	for (const child of [fire, hosting])
		console.log('rss', child.pid, (await Bun.file(`/proc/${child.pid}/status`).text()).match(/VmRSS:.*/)?.[0])
}
let results
try {
	await runDatabaseMigrations(db)
	for (const statement of LABELER_SCHEMA_STATEMENTS) await db.unsafe(statement)
	if (scenario === 'fenced') await recoverFenced()
	else if (scenario === 'recovery') await recover()
	else if (scenario === 'republish') await republish()
	else if (scenario === 'handover') await handover()
	else {
		await exercise()
		await Bun.write('parity-rust.json', JSON.stringify(transcript, null, 2))
		console.log('observations', Object.keys(transcript).length)
	}
} finally {
	results = await Promise.allSettled(children.map(stop))
	relay.stop()
	await db.close()
	await admin.unsafe(`drop database ${name}`)
	await admin.close()
	rmSync(tmp, { recursive: true, force: true })
}
for (const result of results) if (result.status === 'rejected') throw result.reason
