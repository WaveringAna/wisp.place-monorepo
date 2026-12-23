// Run from the repo root inside the disposable parity network, never against a live database.
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import { runDatabaseMigrations } from '../../apps/main-app/src/lib/migrations.ts'
import { LABELER_SCHEMA_STATEMENTS } from '../../packages/@wispplace/database/src/labeler-schema.ts'
import { buildPrivateStorageKey } from '../../packages/@wispplace/private-sites/src/site-id.ts'
import { generateShareToken } from '../../packages/@wispplace/private-sites/src/token.ts'
import { config, did, fixture, fs, settings, site } from './relay.mjs'

const worker = process.argv[2]
const edge = process.argv[3] ?? worker
assert([worker, edge].every((kind) => ['rust', 'bun'].includes(kind)))
const mode = worker === edge ? worker : `${worker}-${edge}`
const run = crypto.randomUUID().replaceAll('-', '')
const tmp = mkdtempSync('/tmp/wisp-parity-')
const admin = new Bun.SQL('postgres://postgres@pg/postgres')
const name = `parity_${run}`
await admin.unsafe(`create database ${name}`)
const database = `postgres://postgres@pg/${name}`
const db = new Bun.SQL(database)
const recovery = process.argv[4] === 'recovery'
const fenced = process.argv[4] === 'fenced'
let waiting = false
let release
const held = new Promise((resolve) => {
	release = resolve
})
const relay = await fixture({
	recovery,
	holdSite: fenced
		? () => {
				waiting = true
				return held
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
	S3_BUCKET: `parity-${worker}`,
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
const children = []
function start(service, binary = service === 'hosting' ? edge : worker, options = {}) {
	const cmd =
		binary === 'rust'
			? [`./services-rs/target/release/${service}`]
			: [process.execPath, '--no-env-file', `apps/${service}-service/src/index.ts`]
	const child = Bun.spawn(cmd, { env: { ...env, ...options }, stdout: 'inherit', stderr: 'inherit' })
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
	const s3 = new Bun.S3Client({
		bucket: env.S3_BUCKET,
		endpoint: env.S3_ENDPOINT,
		region: env.S3_REGION,
		accessKeyId: env.AWS_ACCESS_KEY_ID,
		secretAccessKey: env.AWS_SECRET_ACCESS_KEY,
	})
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
	const launch = (binary, port) => {
		const prefix = binary === 'rust' ? 'services-rs/target/release/firehose' : 'bun'
		return start('firehose', binary, {
			HEALTH_PORT: String(port),
			LEADER_ELECTION: 'true',
			LEADER_POLL_INTERVAL_MS: '200',
			SUPERVISOR_REDIS_LEASE_KEY: `lease:${run}`,
			SUPERVISOR_REDIS_EPOCH_KEY: `epoch:${run}`,
			SUPERVISOR_ADVISORY_LOCK_KEY: run,
			FIREHOSE_SUPERVISOR_PATH: `${process.cwd()}/${prefix}-supervisor`,
			FIREHOSE_WATCHDOG_PATH: `${process.cwd()}/${prefix}-watchdog`,
		})
	}
	const leader = launch(worker, 3124)
	await until('leader', relay.connected)
	const [cid] = await relay.deploy()
	await projected(cid)
	await until('ready', async () => (await status(3124))?.ready)
	const successor = worker === 'rust' ? 'bun' : 'rust'
	launch(successor, 3125)
	await until('standby', async () => (await status(3125))?.readiness === 'standby')
	assert.deepEqual(relay.cursors, [0])
	await stop(leader)
	children.splice(children.indexOf(leader), 1)
	await until('takeover', async () => (await status(3125))?.leadership?.state === 'acquired' && relay.connected())
	assert.deepEqual(relay.cursors, [0, 1])
	const [next] = await relay.update()
	await projected(next)
	await until('successor ready', async () => (await status(3125))?.ready)
	console.log('handover', worker, 'to', successor, 'resumed at', relay.cursors[1])
}
// Unlike the compatibility run, this exercises behavior that deliberately differs from Bun.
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
	if (fenced) await recoverFenced()
	else if (recovery) await recover()
	else if (process.argv[4] === 'handover') await handover()
	else {
		await exercise()
		await Bun.write(`parity-${mode}.json`, JSON.stringify(transcript, null, 2))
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
