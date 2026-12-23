// Run only in tests/compose.yaml's disposable network. Times SIGTERM to exit for both Rust services.
import assert from 'node:assert/strict'
import { once } from 'node:events'
import { connect } from 'node:net'
import { computeCID } from '../../packages/@wispplace/atproto-utils/src/blob.ts'
import { binary, cleanup, env, local, name, setup } from './hosting-fixture.mjs'
import { did, fixture, site } from './relay.mjs'

const release = `${process.cwd()}/services-rs/target/release`
const size = 64 * 1024 * 1024 // More than loopback socket buffers hold, so a paused reader stalls the server.
const pause = 3000
const running = new Set()
const redisUrl = 'redis://127.0.0.1:6379'
const redis = new Bun.RedisClient(redisUrl)
const db = new Bun.SQL(env.DATABASE_URL)
const relay = await fixture()
const leaseKey = `lease:${name}`

function launch(command, options) {
	const child = Bun.spawn([command], { env: { ...env, ...options }, stdout: 'inherit', stderr: 'inherit' })
	running.add(child)
	return child
}
async function until(label, check, limit = 20000) {
	const deadline = performance.now() + limit
	while (performance.now() < deadline) {
		for (const child of running) assert.equal(child.exitCode, null, `service exited before ${label}`)
		if (await check()) return
		await Bun.sleep(20)
	}
	throw Error(`timeout waiting for ${label}`)
}
async function health(port) {
	return fetch(`http://${local}:${port}/health`, { signal: AbortSignal.timeout(1000) })
		.then((r) => r.json())
		.catch(() => null)
}
// `during` runs from the signal on. Past `limit` the process is killed, which fails the exit code check.
async function terminate(child, code, limit, during = async () => {}) {
	running.delete(child)
	const timer = setTimeout(() => child.kill('SIGKILL'), limit)
	const begin = performance.now()
	child.kill('SIGTERM')
	try {
		const [ms] = await Promise.all([child.exited.then(() => performance.now() - begin), during(begin)])
		assert.equal(child.exitCode, code, `exit code after ${Math.round(ms)} ms (signal ${child.signalCode})`)
		return Math.round(ms)
	} finally {
		clearTimeout(timer)
		if (child.exitCode === null) child.kill('SIGKILL')
	}
}
const report = (row) => console.log('grace', JSON.stringify(row))

// Stops reading after the first bytes of the body. The body is all asterisks, which no framing contains.
async function download() {
	const socket = connect(Number(env.PORT), local)
	let head = ''
	let body = false
	let flowing = false
	let received = 0
	const closed = new Promise((resolve) => socket.on('close', resolve))
	socket.on('error', () => {})
	const started = new Promise((resolve) =>
		socket.on('data', (chunk) => {
			if (!body) {
				head += chunk.toString('latin1')
				const end = head.indexOf('\r\n\r\n')
				if (end < 0) return
				body = true
				// Headers can hold asterisks too.
				chunk = Buffer.from(head.slice(end), 'latin1')
				head = head.slice(0, end)
			}
			for (const byte of chunk) if (byte === 42) received++
			if (received && !flowing) {
				socket.pause()
				resolve()
			}
		}),
	)
	await once(socket, 'connect')
	socket.write('GET /large.bin HTTP/1.1\r\nHost: s0.test\r\n\r\n')
	await Promise.race([started, closed, Bun.sleep(10000)])
	assert.ok(head.startsWith('HTTP/1.1 200 ') && received > 0, `no body: ${head.slice(0, 200)}`)
	const stopped = received
	await Bun.sleep(300)
	assert.ok(received < size && received - stopped < size / 4, 'the client did not stall')
	return {
		tier: /^x-cache-tier: (.+)$/im.exec(head)?.[1],
		async rest() {
			flowing = true
			socket.resume()
			await Promise.race([closed, Bun.sleep(10000)])
			socket.destroy()
			return received
		},
	}
}
async function host(cache) {
	const child = launch(binary, {
		CACHE_DIR: `${env.HOME}/${cache}`,
		REDIS_URL: redisUrl,
		WISP_CACHE_INVALIDATION_STREAM: `changes:${name}`,
		WISP_REVALIDATE_STREAM: `repair:${name}`,
	})
	await until('hosting health', async () => (await health(env.PORT))?.status === 'ok')
	return child
}
async function hosting() {
	const { put, publish } = await setup()
	const { cid, key } = await put('large.bin', 'application/octet-stream', Buffer.alloc(size, 42))
	await publish(0, { 'large.bin': cid }, { 'large.bin': key })

	const quiet = await host('idle')
	const idle = connect(Number(env.PORT), local)
	idle.on('error', () => {})
	idle.write('GET /live HTTP/1.1\r\nHost: s0.test\r\n\r\n')
	await once(idle, 'data')
	report({ service: 'hosting', case: 'idle keep-alive', ms: await terminate(quiet, 0, 60000) })
	idle.destroy()

	// The completed cold download leaves the disk copy that the warm cases read.
	for (const tier of ['cold', 'warm']) {
		for (const stalled of [true, false]) {
			const child = await host('large')
			const client = await download()
			assert.equal(client.tier, tier)
			let received
			const ms = await terminate(child, 0, 60000, async () => {
				await Bun.sleep(pause)
				assert.equal(child.exitCode, null, 'exited with a transfer open')
				await assert.rejects(fetch(`http://${local}:${env.PORT}/live`), 'still accepting connections')
				if (!stalled) received = await client.rest()
			})
			if (stalled) received = await client.rest()
			report({ service: 'hosting', case: stalled ? 'stalled' : 'completed', tier, ms, received, size })
			if (stalled) assert.ok(received < size && ms >= 9500, 'a stalled transfer must be cut off')
			else assert.equal(received, size)
		}
	}
}

// Stands between the worker and the fixture. It holds blob downloads open, and records the cursor
// each relay connection asked for and how many commits it was sent.
const gate = { held: 0, opened: Promise.resolve(), open() {} }
function closeGate() {
	gate.held = 0
	gate.opened = new Promise((resolve) => {
		gate.open = resolve
	})
}
const connections = []
const proxy = Bun.serve({
	hostname: local,
	port: 0,
	idleTimeout: 0,
	async fetch(request, server) {
		const { pathname, search, searchParams } = new URL(request.url)
		const connection = { cursor: searchParams.get('cursor'), commits: 0 }
		if (server.upgrade(request, { data: { search, connection } })) return
		if (pathname.endsWith('.getBlob')) {
			gate.held++
			await gate.opened
			// A download its worker abandoned must not count as one of its successor's.
			if (request.signal.aborted) return new Response(null, { status: 503 })
		}
		return fetch(relay.url + pathname + search)
	},
	websocket: {
		open(ws) {
			const { search, connection } = ws.data
			connections.push(connection)
			ws.data.upstream = new WebSocket(relay.url.replace('http:', 'ws:') + search)
			ws.data.upstream.binaryType = 'arraybuffer'
			ws.data.upstream.onmessage = ({ data }) => {
				connection.commits++
				ws.send(data)
			}
			ws.data.upstream.onclose = () => ws.close()
		},
		close(ws) {
			ws.data.upstream.close()
		},
		message() {},
	},
})
const service = proxy.url.origin.replace('http:', 'ws:')
const cursorKey = `wisp:firehose-cursor:${Bun.SHA256.hash(`${service}/`, 'hex')}`
const repairs = `firehose-repair:${name}`
let replicas = 0
function replica() {
	const port = 3460 + replicas++
	const child = launch(`${release}/firehose`, {
		NODE_ENV: 'development',
		LOCAL_DEV: 'true',
		WISP_ALLOW_LOCALHOST_FETCH: '1',
		WISP_PLC_DIRECTORY_URL: relay.url,
		PDS_FETCH_REWRITE_FROM: relay.url,
		PDS_FETCH_REWRITE_TO: proxy.url.origin,
		CACHE_DIR: `${env.HOME}/firehose-${port}`,
		HEALTH_PORT: String(port),
		REDIS_URL: redisUrl,
		WISP_CACHE_INVALIDATION_STREAM: `changes:${name}`,
		WISP_REVALIDATE_STREAM: repairs,
		FIREHOSE_SOURCE_MODE: 'dev-pds',
		FIREHOSE_SERVICE: service,
		LEADER_ELECTION: 'true',
		LEADER_POLL_INTERVAL_MS: '200',
		// Only a shutdown saves the cursor within this test.
		CURSOR_SAVE_INTERVAL_MS: '300000',
		SUPERVISOR_REDIS_LEASE_KEY: leaseKey,
		SUPERVISOR_REDIS_EPOCH_KEY: `epoch:${name}`,
		SUPERVISOR_ADVISORY_LOCK_KEY: name,
		FIREHOSE_SUPERVISOR_PATH: `${release}/firehose-supervisor`,
		FIREHOSE_WATCHDOG_PATH: `${release}/firehose-watchdog`,
	})
	return { child, port }
}
const leads = async ({ port }) => (await health(port))?.leadership?.state === 'acquired'
const waits = async ({ port }) => (await health(port))?.readiness === 'standby'
async function record() {
	const [row] = await db`select record_cid from site_cache where did=${did} and rkey=${site}`
	return row?.record_cid
}

// Follows the lease from the signal until its holder gave it up. One MGET reads both keys at one instant.
async function handoff(begin, token, cursor) {
	while (performance.now() - begin < 120000) {
		const [lease, saved] = await redis.send('MGET', [leaseKey, cursorKey])
		if (lease !== token) {
			assert.equal(saved, cursor, 'the lease was given up before the checkpoint')
			return Math.round(performance.now() - begin)
		}
		await Bun.sleep(10)
	}
	throw Error('the lease was never given up')
}
async function stopLeader({ child }, label, cursor) {
	const token = await redis.get(leaseKey)
	assert.ok(token)
	let released
	const ms = await terminate(child, 0, 120000, async (begin) => {
		released = await handoff(begin, token, cursor)
	})
	report({ service: 'firehose', case: label, ms, released, cursor })
	return ms
}
async function takeover(replica, count, cursor) {
	await until('takeover', async () => (await leads(replica)) && connections[count - 1]?.commits === 1)
	assert.equal(connections.length, count)
	assert.equal(connections[count - 1].cursor, cursor)
}
async function settled({ port }) {
	await until('settled work', async () => {
		const state = (await health(port))?.firehose
		return state?.activeHandlers === 0 && state.queueSize === 0
	})
}
// A stopping worker cancels accepted work instead of finishing it. Its checkpoint stays before the
// first unfinished commit, and the next leader replays from there.
async function firehose() {
	const first = replica()
	await until('first leader', async () => (await leads(first)) && relay.connected())
	const second = replica()
	await until('standby', () => waits(second))
	assert.equal(await redis.get(cursorKey), null)

	// The very first commit: no cursor exists yet, and a missing one would skip it on a real relay.
	closeGate()
	const [cid, settingsCid] = await relay.deploy()
	await until('a held download', () => gate.held > 0)
	let ms = await stopLeader(first, 'first commit pending', '0')
	assert.ok(ms < 5000, 'a held download must be cancelled, not awaited')
	await takeover(second, 2, '0')
	assert.equal(await record(), undefined, 'the stopped worker applied unfinished work')
	relay.gets.length = 0
	gate.open()
	await until('replayed first commit', async () => (await record()) === cid)
	await until('replayed settings', async () => {
		const [row] = await db`select record_cid from site_settings_cache where did=${did} and rkey=${site}`
		return row?.record_cid === settingsCid
	})
	await settled(second)
	assert.equal(relay.gets.length, 8)
	assert.equal(new Set(relay.gets).size, 8, 'a file was downloaded twice')

	const third = replica()
	await until('second standby', () => waits(third))
	closeGate()
	const [next] = await relay.update()
	await until('a second held download', () => gate.held > 0)
	ms = await stopLeader(second, 'later commit pending', '1')
	assert.ok(ms < 5000, 'a held download must be cancelled, not awaited')
	await takeover(third, 3, '1')
	assert.equal(await record(), cid, 'the stopped worker applied unfinished work')
	relay.gets.length = 0
	gate.open()
	await until('replayed update', async () => (await record()) === next)
	await settled(third)
	assert.deepEqual(relay.gets, [computeCID(Buffer.from('<a href="/about">home 2</a>'))])

	await stopLeader(third, 'idle', '2')
	assert.deepEqual(connections, [
		{ cursor: null, commits: 1 },
		{ cursor: '0', commits: 2 },
		{ cursor: '1', commits: 1 },
	])
	const stream = await redis.send('XINFO', ['STREAM', repairs])
	assert.equal(stream['entries-added'], 0, 'replay alone must recover the work, without a repair')
}

const watchdog = setTimeout(() => {
	console.error('grace test exceeded its time limit')
	for (const child of running) child.kill('SIGKILL')
	process.exit(1)
}, 300000)
try {
	await hosting()
	await firehose()
} finally {
	gate.open()
	for (const child of running) child.kill('SIGKILL')
	await Promise.all([...running].map((child) => child.exited))
	// After a failure, orphaned supervisors still have to give up their database sessions.
	await Bun.sleep(3000)
	proxy.stop(true)
	relay.stop()
	await redis.send('DEL', [cursorKey, leaseKey, `epoch:${name}`, `changes:${name}`, `repair:${name}`, repairs])
	redis.close()
	await db.close()
	await cleanup()
	clearTimeout(watchdog)
}
