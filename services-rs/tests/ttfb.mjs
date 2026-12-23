// Run only in tests/compose.yaml's disposable network. Time from request write through first data.
import assert from 'node:assert/strict'
import { once } from 'node:events'
import { connect, createServer } from 'node:net'
import { binary, cleanup, env, local, name, setup, start, stop } from './hosting-fixture.mjs'

const delay = Number(process.argv[2] ?? 0)
assert([0, 8].includes(delay))
const count = 100
// A sensitivity test, not a WAN simulation. Delay each client write on its way to the database.
const proxy = createServer((socket) => {
	const upstream = connect(5432, 'pg')
	socket.on('error', () => upstream.destroy())
	upstream.on('error', () => socket.destroy())
	socket.on('close', () => upstream.destroy())
	upstream.pipe(socket)
	socket.on('data', (bytes) =>
		setTimeout(() => {
			if (!upstream.destroyed) upstream.write(bytes)
		}, delay),
	)
})
const asset = Buffer.alloc(65536, 42)
function page(i) {
	const body = Buffer.alloc(4096, 65)
	body.write(`site ${i}`)
	return body
}
async function seed() {
	const { put, publish } = await setup()
	const bin = await put('asset.bin', 'application/octet-stream', asset)
	for (let i = 0; i <= count; i++) {
		const html = await put('index.html', 'text/html', page(i))
		const cids = { 'index.html': html.cid, 'asset.bin': bin.cid },
			keys = { 'index.html': html.key, 'asset.bin': bin.key }
		await publish(i, cids, keys)
	}
}

// The test bodies are never compressed. Cold replies may be chunked.
function decode(data) {
	const parts = []
	while (true) {
		const line = data.indexOf('\r\n')
		assert(line > 0)
		const n = Number.parseInt(data.toString('ascii', 0, line), 16)
		assert(Number.isSafeInteger(n) && n >= 0 && n <= data.length - line - 4)
		if (n === 0) return Buffer.concat(parts)
		parts.push(data.subarray(line + 2, line + 2 + n))
		data = data.subarray(line + 4 + n)
	}
}
async function request(i, file = false) {
	const socket = connect(Number(env.PORT), local)
	socket.setTimeout(5000, () => socket.destroy(Error('request timed out')))
	await once(socket, 'connect')
	const data = []
	let first
	socket.on('data', (chunk) => {
		first ??= performance.now()
		data.push(chunk)
	})
	const wire = `GET /${file ? 'asset.bin' : ''} HTTP/1.1\r\nHost: s${i}.test\r\nConnection: close\r\n\r\n`
	const done = once(socket, 'end')
	const start = performance.now()
	socket.write(wire)
	await done
	const end = performance.now()
	const raw = Buffer.concat(data),
		sep = raw.indexOf('\r\n\r\n')
	const headers = raw.toString('ascii', 0, sep)
	assert(headers.startsWith('HTTP/1.1 200 '), headers)
	assert.equal(/^x-site: (.+)$/im.exec(headers)?.[1], `s${i}`, headers)
	const body = raw.subarray(sep + 4)
	const bytes = /transfer-encoding: chunked/i.test(headers) ? decode(body) : body
	assert(bytes.equals(file ? asset : page(i)))
	return { tier: /^x-cache-tier: (.+)$/im.exec(headers)?.[1], first: first - start, total: end - start }
}
async function sample(label, n, tier, read) {
	const rows = []
	for (let i = 1; i <= n; i++) {
		const row = await read(i)
		assert.equal(row.tier, tier)
		rows.push(row)
	}
	function percentiles(key) {
		const sorted = rows.map((row) => row[key]).sort((a, b) => a - b)
		return [0.5, 0.95, 0.99].map((p) => sorted[Math.ceil(n * p) - 1])
	}
	console.log(JSON.stringify({ name, delay, label, n, first: percentiles('first'), total: percentiles('total') }))
}
let server
try {
	await seed()
	if (delay) {
		proxy.listen(0, local)
		await once(proxy, 'listening')
		env.DATABASE_URL = `postgres://postgres@${local}:${proxy.address().port}/${name}`
	}
	console.log(name, Bun.SHA256.hash(await Bun.file(binary).bytes(), 'hex'))
	server = await start()
	assert.equal((await request(0)).tier, 'cold')
	assert.equal((await request(0, true)).tier, 'cold')
	for (let i = 0; i < 30; i++) {
		await request(0)
		await request(0, true)
	}
	await sample('hot', 500, 'hot', () => request(0))
	await sample('disk', 500, 'warm', () => request(0, true))
	await sample('cold', count, 'cold', (i) => request(i))
} finally {
	try {
		await stop(server)
	} finally {
		if (delay) proxy.close()
		await cleanup()
	}
}
