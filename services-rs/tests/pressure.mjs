// Run only in tests/compose.yaml's disposable network. A full 200,000-object flat cas/ directory takes a 112 MiB arrival.
// Usage: taskset -c 2,3 bun --no-env-file services-rs/tests/pressure.mjs [mean object bytes]
// The fixture gives the server CPUs 0 and 1. The default mean, 4096, evicts 28,672 files. 53687 fills the default 10 GiB
// cap and evicts 2,188. Bodies are sparse, metadata is real: allow 1 GB of disk and 400,000 inodes under /tmp.
import assert from 'node:assert/strict'
import {
	closeSync,
	ftruncateSync,
	mkdirSync,
	openSync,
	readdirSync,
	readFileSync,
	statSync,
	writeFileSync,
} from 'node:fs'
import { access } from 'node:fs/promises'
import { computeCID } from '../../packages/@wispplace/atproto-utils/src/blob.ts'
import { casKey } from '../../packages/@wispplace/fs-utils/src/cas-key.ts'
import { binary, cleanup, env, local, name, setup, start, stop } from './hosting-fixture.mjs'

const mean = Number(process.argv[2] ?? 4096)
assert(Number.isInteger(mean) && mean >= 1024 && mean <= 65536)
const objects = 200_000
const arrivalSize = 112 * 1024 * 1024
const watchdog = setTimeout(() => {
	console.error('drill exceeded five minutes')
	process.exit(1)
}, 300_000)

const cas = `${env.CACHE_DIR}/cas`
const file = (key) => `${env.CACHE_DIR}/${key}`
const sha = (data) => Bun.SHA256.hash(data, 'hex')
// Comparable with the download process's clock.
const now = () => performance.timeOrigin + performance.now()

function writeMeta({ key, size, cid, mimeType, checksum, at }) {
	const date = new Date(at).toISOString()
	const info = {
		key,
		size,
		createdAt: date,
		lastAccessed: date,
		accessCount: 0,
		compressed: false,
		checksum,
		customMetadata: { mimeType, sourceCid: cid },
	}
	writeFileSync(`${file(key)}.meta`, JSON.stringify(info, null, 2))
}

const kinds = [
	['html', 'text/html'],
	['css', 'text/css'],
	['js', 'text/javascript'],
	['png', 'image/png'],
	['woff2', 'font/woff2'],
]
/** Sparse bodies, returned least recently used first. Directory order is unrelated to that order. */
function seedIdle(count) {
	const idle = new Array(count)
	const oldest = Date.now() - 7 * 86_400_000
	for (let i = 0; i < count; i++) {
		const rank = (i * 7919) % count
		const [extension, mimeType] = kinds[rank % kinds.length]
		const id = Buffer.from(`idle ${rank}`)
		const cid = computeCID(id)
		const key = casKey({ path: `f.${extension}`, mimeType, cid })
		const size = Math.floor(mean * [0.25, 0.5, 1, 2.25][rank % 4])
		const body = openSync(file(key), 'wx')
		ftruncateSync(body, size)
		closeSync(body)
		writeMeta({ key, size, cid, mimeType, checksum: sha(id), at: oldest + rank * 1000 })
		idle[rank] = { key, size }
	}
	return idle
}

const pages = []
const images = []
const ready = { path: 'ready.css', data: Buffer.alloc(4096, 32) }
const arrival = { path: 'arrival.mp4', data: Buffer.alloc(arrivalSize, 77) }
for (let at = 0; at < arrivalSize; at += 4096) arrival.data.writeUInt32LE(at, at)

async function seed() {
	const { put, publish } = await setup()
	const cids = {},
		keys = {}
	async function add(entry, mimeType, cached) {
		const { cid, key } = await put(entry.path, mimeType, entry.data)
		entry.key = key
		cids[entry.path] = cid
		keys[entry.path] = key
		if (!cached) return
		writeFileSync(file(key), entry.data)
		writeMeta({ key, size: entry.data.length, cid, mimeType, checksum: sha(entry.data), at: Date.now() })
	}
	mkdirSync(cas, { recursive: true })
	for (let i = 0; i < 8; i++) {
		pages.push({ path: `p${i}.html`, data: Buffer.alloc(4096, 65 + i) })
		await add(pages[i], 'text/html', true)
	}
	for (let i = 0; i < 16; i++) {
		images.push({ path: `i${i}.png`, data: Buffer.alloc(16384, 65 + i) })
		await add(images[i], 'image/png', true)
	}
	await add(ready, 'text/css', false)
	await publish(0, cids, keys)
	const video = await put(arrival.path, 'video/mp4', arrival.data)
	arrival.key = video.key
	await publish(1, { [arrival.path]: video.cid }, { [arrival.path]: video.key })
	return seedIdle(objects - pages.length - images.length - 1)
}

async function read({ path, data }) {
	const response = await fetch(`http://${local}:${env.PORT}/${path}`, {
		headers: { Host: 's0.test', 'Accept-Encoding': 'identity' },
		signal: AbortSignal.timeout(10_000),
	})
	assert.equal(response.status, 200)
	assert.equal(response.headers.get('x-site'), 's0')
	assert(Buffer.from(await response.arrayBuffer()).equals(data), path)
	return response.headers.get('x-cache-tier')
}

/** Its own process, so receiving 112 MiB does not delay the latency probes. */
async function download(tier) {
	const code = `
		const response = await fetch('http://${local}:${env.PORT}/${arrival.path}', {
			headers: { Host: 's1.test', 'Accept-Encoding': 'identity' },
			signal: AbortSignal.timeout(60_000),
		})
		const hash = new Bun.SHA256()
		const chunks = []
		let size = 0
		let end
		for await (const chunk of response.body) {
			chunks.push(chunk)
			size += chunk.length
			end = performance.timeOrigin + performance.now()
		}
		for (const chunk of chunks) hash.update(chunk)
		console.log(JSON.stringify({
			end,
			status: response.status,
			tier: response.headers.get('x-cache-tier'),
			size,
			hash: hash.digest('hex'),
		}))`
	const child = Bun.spawn([process.execPath, '--no-env-file', '-e', code], { stdout: 'pipe', stderr: 'inherit' })
	const [output, status] = await Promise.all([new Response(child.stdout).text(), child.exited])
	assert.equal(status, 0, 'download failed')
	const { end, ...result } = JSON.parse(output)
	assert.deepEqual(result, { status: 200, tier, size: arrivalSize, hash: arrival.hash })
	return end
}

let done = false
let failure
const samples = []
async function probe(kind, visit) {
	try {
		for (let i = 0; !done; i++) {
			const start = now()
			await visit(i)
			samples.push({ kind, start, end: now() })
			await Bun.sleep(2)
		}
	} catch (error) {
		failure ??= error
	}
}
function startProbes() {
	async function visit(entry, tier) {
		assert.equal(await read(entry), tier)
	}
	const probes = [probe('timer', () => Bun.sleep(1))]
	for (let n = 0; n < 2; n++) probes.push(probe('hot', (i) => visit(pages[(i + n) % pages.length], 'hot')))
	// More disk readers than server threads: a wait on the disk index can then stall every request.
	for (let n = 0; n < 4; n++) probes.push(probe('warm', (i) => visit(images[(i + n * 4) % images.length], 'warm')))
	return Promise.all(probes)
}
/** Every request in flight at any point between two times. */
function latency(from, to) {
	const result = {}
	for (const kind of ['timer', 'hot', 'warm']) {
		const times = samples
			.filter((s) => s.kind === kind && s.end > from && s.start < to)
			.map((s) => s.end - s.start)
			.sort((a, b) => a - b)
		assert(times.length > 0, `no ${kind} samples`)
		const [p50, p99, max] = [0.5, 0.99, 1].map((p) => round(times[Math.ceil(times.length * p) - 1]))
		result[kind] = { n: times.length, p50, p99, max }
	}
	return result
}
const round = (ms) => Math.round(ms * 100) / 100

const exists = (path) =>
	access(path).then(
		() => true,
		() => false,
	)
/** When a condition was first seen to hold, to about a millisecond. */
async function until(what, seconds, condition) {
	const deadline = now() + seconds * 1000
	while (!(await condition())) {
		assert.ifError(failure)
		assert(!done && now() < deadline, `gave up waiting for ${what}`)
		await Bun.sleep(1)
	}
	return now()
}
function memory(pid) {
	const status = readFileSync(`/proc/${pid}/status`, 'utf8')
	const mib = (field) => round(Number(new RegExp(`^${field}:\\s+(\\d+) kB$`, 'm').exec(status)[1]) / 1024)
	return { rss: mib('VmRSS'), peak: mib('VmHWM') }
}

/** After shutdown: exactly the least recently used files are gone, and the bytes fit. */
function verify(idle, victims, evictedBytes, capacity) {
	const kept = [...idle.slice(victims), ...pages, ...images, ready, arrival]
	const names = new Set(readdirSync(cas))
	assert.equal(names.size, kept.length * 2)
	let bytes = 0
	for (const { key } of kept) {
		const base = key.slice('cas/'.length)
		assert(names.has(base) && names.has(`${base}.meta`), key)
		bytes += statSync(file(key)).size
	}
	assert.equal(bytes, capacity - evictedBytes + arrivalSize)
	assert(bytes <= capacity)
	assert.equal(sha(readFileSync(file(arrival.key))), arrival.hash)
	const info = JSON.parse(readFileSync(`${file(arrival.key)}.meta`, 'utf8'))
	assert.deepEqual([info.key, info.size], [arrival.key, arrivalSize])
	assert.deepEqual(readdirSync(`${env.CACHE_DIR}/.staging`), [])
	return bytes
}

let server
let probing
try {
	arrival.hash = sha(arrival.data)
	const idle = await seed()
	arrival.data = undefined
	// Keep the seed's own writeback out of the measurement.
	assert.equal(Bun.spawnSync(['sync', '-f', cas]).exitCode, 0)
	const capacity =
		idle.reduce((sum, { size }) => sum + size, 0) +
		[...pages, ...images, ready].reduce((sum, { data }) => sum + data.length, 0)
	let victims = 0,
		evictedBytes = 0
	while (evictedBytes < arrivalSize) evictedBytes += idle[victims++].size

	console.log(name, sha(await Bun.file(binary).bytes()))
	const started = now()
	server = await start({
		...env,
		WARM_CACHE_SIZE: String(capacity),
		// A page that expired from memory mid-run would be read from disk.
		HOT_CACHE_TTL: '3600',
	})
	// The first copy to disk waits for the index. This one fills the tier to its last byte.
	assert.equal(await read(ready), 'cold')
	const indexed = await until('the disk index', 120, () => exists(file(ready.key)))
	const startup = memory(server.pid)
	for (const page of pages) await until('a page in memory', 10, async () => (await read(page)) === 'hot')
	for (const image of images) assert.equal(await read(image), 'warm')
	assert(await exists(file(idle[0].key)), 'nothing is evicted before the arrival')

	probing = startProbes()
	const baseline = now()
	await Bun.sleep(3000)
	assert.ifError(failure)
	// Restart the peak at the current size, so indexing does not hide what the arrival needs.
	writeFileSync(`/proc/${server.pid}/clear_refs`, '5')
	const before = memory(server.pid)
	const requested = now()
	const [received, removing, published] = await Promise.all([
		download('cold'),
		until('the first eviction', 90, async () => !(await exists(file(idle[0].key)))),
		until('the arrival on disk', 90, () => exists(file(arrival.key))),
	])
	const after = memory(server.pid)
	const evicting = Math.min(received, removing)
	// Let requests that were waiting at the end finish and be counted.
	await Bun.sleep(1000)
	done = true
	await probing
	assert.ifError(failure)
	await download('warm')
	await stop(server)
	server = undefined
	const bytes = verify(idle, victims, evictedBytes, capacity)

	console.log(
		JSON.stringify({
			name,
			mean,
			objects,
			capacity,
			bytes,
			evicted: { objects: victims, bytes: evictedBytes },
			ms: {
				index: round(indexed - started),
				transfer: round(received - requested),
				// The client can see its last byte after the server has begun evicting.
				firstRemoval: round(removing - received),
				removal: round(published - removing),
				eviction: round(published - evicting),
			},
			latency: {
				baseline: latency(baseline, requested),
				transfer: latency(requested, evicting),
				eviction: latency(evicting, published),
			},
			memoryMiB: { startup, before, after },
		}),
	)
} finally {
	done = true
	await probing
	try {
		await stop(server)
	} finally {
		await cleanup()
		clearTimeout(watchdog)
	}
}
