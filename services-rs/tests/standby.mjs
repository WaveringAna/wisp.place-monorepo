// Disposable physical standby only. Do not pause WAL replay on a shared cluster.
import assert from 'node:assert/strict'
import { once } from 'node:events'
import { connect, createServer } from 'node:net'
import { binary, cleanup, env, local, name, setup, stop } from './hosting-fixture.mjs'

const replica = new Bun.SQL('postgres://postgres@standby/postgres')
const db = new Bun.SQL(env.DATABASE_URL)
const labeler = 'did:plc:bbbbbbbbbbbbbbbbbbbbbbbb'
const subject = 'at://did:plc:aaaaaaaaaaaaaaaaaaaaaaaa/place.wisp.fs/s1'
const port = 3751
let host
const ages = []
const metrics = Bun.serve({
	hostname: local,
	port: 0,
	async fetch(request) {
		const raw = await request.bytes()
		const body = JSON.parse(new TextDecoder().decode(raw[0] === 31 ? Bun.gunzipSync(raw) : raw))
		const exported = body.resourceMetrics[0].scopeMetrics[0].metrics
		const age = exported.find((m) => m.name === 'hosting_takedown_list_age_seconds')
		if (age) {
			const value = age.gauge.dataPoints[0].asDouble
			ages.push(value)
			console.log('last verified seconds ago', value)
		}
		return new Response(null, { status: 204 })
	},
})
let online = false
const primary = createServer((socket) => {
	if (!online) {
		// A local HAProxy accepts the SSLRequest before it knows the primary is down.
		socket.on('error', () => socket.destroy())
		socket.once('data', () => setTimeout(() => socket.end(), 3000))
		return
	}
	const server = connect(5432, 'pg')
	socket.on('error', () => server.destroy())
	server.on('error', () => socket.destroy())
	socket.on('close', () => server.destroy())
	socket.pipe(server).pipe(socket)
})
const start = performance.now()
async function until(label, probe, limit = 20000) {
	const deadline = performance.now() + limit
	while (!(await probe())) {
		assert(!host || host.exitCode === null, 'hosting exited')
		assert(performance.now() < deadline, label)
		await Bun.sleep(100)
	}
	console.log(label, Math.round(performance.now() - start))
}
async function caughtUp() {
	const [{ lsn }] = await db`select pg_current_wal_insert_lsn()::text as lsn`
	await until(
		'standby caught up',
		async () => (await replica`select pg_last_wal_replay_lsn() >= ${lsn}::pg_lsn as ok`)[0].ok,
	)
}
const get = (path, i = 0) =>
	fetch(`http://${local}:${port}${path}`, { headers: { Host: `s${i}.test` }, signal: AbortSignal.timeout(4000) })
async function status(path, i) {
	const response = await get(path, i)
	await response.arrayBuffer()
	return response.status
}
try {
	const { put, publish } = await setup()
	const { key, cid } = await put('index.html', 'text/html', Buffer.from('hello'))
	for (const i of [0, 1]) await publish(i, { 'index.html': cid }, { 'index.html': key })
	await db`insert into labeler_labels(src,uri,val,cts,sig) values(${labeler},${subject},'!takedown','2026-01-01T00:00:00.000Z','test')`
	await caughtUp()
	await replica`select pg_wal_replay_pause()`
	const options = {
		...env,
		PORT: String(port),
		GRAFANA_PROMETHEUS_URL: metrics.url.origin,
		GRAFANA_PROMETHEUS_ENCODING: 'json',
		WISP_LABELER_DID: labeler,
		DATABASE_URL: `postgres://postgres@${local}:${port + 1}/${name}`,
		DATABASE_READ_URL: `postgres://postgres@standby/${name}`,
	}
	primary.listen(port + 1, local)
	await once(primary, 'listening')
	host = Bun.spawn([binary], { env: options, stdout: 'inherit', stderr: 'inherit' })
	// Allow several attempts. A paused standby cannot authorize startup even when
	// the proxy drops every connection to the primary.
	await Bun.sleep(13000)
	assert.equal(await status('/health'), 503)
	const denied = await get('/')
	assert.deepEqual(ages, [], 'no age before the first list')
	assert.equal(denied.status, 503)
	assert.equal(denied.headers.get('retry-after'), '5')
	assert.match(denied.headers.get('cache-control'), /no-store/)
	await denied.arrayBuffer()
	await replica`select pg_wal_replay_resume()`
	await until('fresh replica', async () => (await status('/health')) === 200, 30000)
	assert.equal(await status('/'), 200)
	assert.equal(await status('/', 1), 451)

	// A successful load must survive an outage longer than the old 40 s expiry.
	await replica`select pg_wal_replay_pause()`
	await db`insert into labeler_labels(src,uri,val,neg,cts,sig) values(${labeler},${subject},'!takedown',true,'2026-01-02T00:00:00.000Z','test')`
	await Bun.sleep(42000)
	assert.equal(await status('/health'), 200)
	assert.equal(await status('/'), 200)
	assert.equal(await status('/', 1), 451)
	assert(
		ages.some((age) => age >= 20),
		'failed refreshes must not reset the age',
	)
	console.log('retained replica list', Math.round(performance.now() - start))
	await replica`select pg_wal_replay_resume()`
	await caughtUp()
	await until('replica refreshed', async () => (await status('/', 1)) === 200, 30000)

	await replica`select pg_wal_replay_pause()`
	await db`insert into labeler_labels(src,uri,val,cts,sig) values(${labeler},${subject},'!takedown','2026-01-03T00:00:00.000Z','test')`
	online = true
	await until('primary took over', async () => (await status('/', 1)) === 451, 30000)
	await until('age reset', () => ages.at(-1) < 15)
} finally {
	await replica`select pg_wal_replay_resume()`
	await stop(host)
	metrics.stop(true)
	primary.close()
	await Promise.all([db.close(), replica.close()])
	await cleanup()
}
