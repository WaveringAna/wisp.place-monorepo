// Inside the disposable parity network. Each trace starts with both tiers empty.
import assert from 'node:assert/strict'
import { binary, cleanup, env, local, name, setup, start, stop } from './hosting-fixture.mjs'

const seed = Number(process.argv[2] ?? 1)
let state = seed
function random() {
	state = (Math.imul(1664525, state) + 1013904223) >>> 0
	return state / 2 ** 32
}
const size = 4096
const paths = []
async function seedSite(put, publish, i, count, extension) {
	const cids = {},
		keys = {}
	paths[i] = []
	for (let k = 0; k < count; k++) {
		const path = `p${k}.${extension}`
		const data = Buffer.alloc(size, 65)
		data.write(`${i}/${path}`)
		const { cid, key } = await put(path, extension === 'css' ? 'text/css' : 'text/html', data)
		cids[path] = cid
		keys[path] = key
		paths[i].push({ path, data })
	}
	await publish(i, cids, keys)
}
async function trace(label, site, run) {
	const options = {
		...env,
		CACHE_DIR: `${env.CACHE_DIR}/${label}`,
		HOT_CACHE_SIZE: String(32 * size),
		HOT_CACHE_COUNT: '32',
		WARM_CACHE_SIZE: String(96 * size),
	}
	const server = await start(options, 'pipe')
	const logs = new Response(server.stdout).text()
	const tiers = { hot: 0, warm: 0, cold: 0, coalesced: 0 }
	async function read(k) {
		const { path, data } = paths[site][k]
		const response = await fetch(`http://${local}:${env.PORT}/${path}`, {
			headers: { Host: `s${site}.test`, 'Accept-Encoding': 'identity' },
			signal: AbortSignal.timeout(5000),
		})
		assert.equal(response.status, 200)
		assert.equal(response.headers.get('x-site'), `s${site}`)
		assert(Buffer.from(await response.arrayBuffer()).equals(data))
		const tier = response.headers.get('x-cache-tier')
		assert(Object.hasOwn(tiers, tier))
		tiers[tier]++
	}
	try {
		await run(read)
	} finally {
		await stop(server)
	}
	const output = await logs
	const gets = output.split('[S3] GetObject').length - 1
	assert(gets > 0)
	// The burst site contains no HTML, so there are no speculative reads in this count.
	if (label === 'burst') assert.equal(tiers.cold, gets, 'one cold response per S3 GET')
	else assert.equal(tiers.coalesced, 0, 'serial visitors do not share downloads')
	console.log(JSON.stringify({ name, seed, label, ...tiers, gets }))
}
async function cycle(read, start, n, repeats) {
	for (let r = 0; r < repeats; r++) for (let k = 0; k < n; k++) await read(start + k)
}
try {
	const { put, publish } = await setup()
	await seedSite(put, publish, 0, 384, 'css')
	await seedSite(put, publish, 1, 160, 'html')
	await seedSite(put, publish, 2, 6, 'html')
	console.log(name, Bun.SHA256.hash(await Bun.file(binary).bytes(), 'hex'))
	await trace('scan', 0, async (read) => {
		for (let phase = 0; phase < 5; phase++) {
			await cycle(read, 0, 16, 4)
			await cycle(read, 16 + phase * 72, 72, 1)
		}
		await cycle(read, 0, 16, 1)
	})
	await trace('skew', 0, async (read) => {
		for (let i = 0; i < 3000; i++) await read(Math.floor(256 * random() ** 3))
	})
	await trace('shift', 0, async (read) => {
		for (let phase = 0; phase < 8; phase++) await cycle(read, phase * 24, 24, 5)
	})
	for (const [label, site] of [
		['large', 1],
		['small', 2],
	])
		await trace(label, site, async (read) => {
			await read(0)
			// Give background HTML warming time to finish before navigation.
			await Bun.sleep(1500)
			await cycle(read, 0, 6, 4)
		})
	await trace('burst', 0, async (read) => {
		for (let i = 0; i < 16; i++) await Promise.all(Array.from({ length: 32 }, () => read(i)))
	})
	// Each new set fits in memory, but not if all the previous winners are pinned.
	await trace('near-capacity', 0, async (read) => {
		for (let phase = 0; phase < 8; phase++) await cycle(read, phase * 30, 30, 10)
	})
	await trace('stable', 0, (read) => cycle(read, 0, 30, 80))
} finally {
	await cleanup()
}
