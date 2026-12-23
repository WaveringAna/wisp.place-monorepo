// Run in the benchmark image: ./hosting is compiled Bun, not a source-mode import.
import assert from 'node:assert/strict'
import { binary, cleanup, env, local, name, setup, stop } from './hosting-fixture.mjs'

const url = `http://${local}:${env.PORT}`
const stream = `rollback:${name}`
const options = { ...env, REDIS_URL: `redis://${local}:6379`, WISP_CACHE_INVALIDATION_STREAM: stream }
const redis = new Bun.RedisClient(options.REDIS_URL)
const cursor = Bun.file(`${env.HOME}/cache-invalidation.lastid`)
const visits = Bun.file(`${env.HOME}/site-visits.json`)
const marker = () =>
	redis.send('XADD', [stream, '*', 'action', 'domain', 'domainKind', 'wisp', 'domain', 'changed.wisp.test'])
const path = 'site.bin'
const body = Buffer.alloc(96 * 1024, 99)

async function run(program, sites, tier, previous) {
	const host = Bun.spawn([program], { env: options, stdout: 'pipe', stderr: 'inherit' })
	const logs = new Response(host.stdout).text()
	async function until(label, check) {
		const deadline = Date.now() + 15000
		while (!(await check())) {
			assert(host.exitCode === null && Date.now() < deadline, `waiting for ${label} on ${program}`)
			await Bun.sleep(40)
		}
	}
	let next
	try {
		await until(
			'replay',
			async () =>
				(
					await fetch(`${url}/health`)
						.then((res) => res.json())
						.catch(() => null)
				)?.cacheInvalidation?.replayState === 'healthy',
		)
		for (const site of sites) {
			const response = await fetch(`${url}/${path}`, { headers: { Host: `s${site}.test` } })
			assert.equal(response.status, 200)
			assert.equal(response.headers.get('x-site'), `s${site}`)
			assert.equal(response.headers.get('x-cache-tier'), tier)
			assert(Buffer.from(await response.arrayBuffer()).equals(body))
		}
		next = await marker()
		await until('new durable cursor', async () => (await cursor.text().catch(() => '')).trim() === next)
	} finally {
		await stop(host)
		const text = await logs
		if (previous)
			assert(
				text.split('\n').some((line) => line.includes('Replay cursor loaded') && line.includes(previous)),
				text.slice(-1000),
			)
	}
	assert.equal((await cursor.text()).trim(), next)
	console.log(program, tier, 'resumed', previous, 'saved', next)
	return next
}

try {
	const { put, publish } = await setup()
	const { cid, key } = await put(path, 'application/octet-stream', body)
	for (let i = 0; i < 3; i++) await publish(i, { [path]: cid }, { [path]: key })
	const first = await run(binary, [0], 'cold')
	const rustVisit = (await visits.json()).find((v) => v.rkey === 's0')
	assert(rustVisit?.at > 0)
	const second = await run('./hosting', [1], 'warm', first)
	const saved = await visits.json()
	assert.deepEqual(
		saved.find((v) => v.rkey === 's0'),
		rustVisit,
	)
	assert(saved.some((v) => v.rkey === 's1'))
	await run(binary, [2], 'warm', second)
	assert.deepEqual((await visits.json()).map((v) => v.rkey).sort(), ['s0', 's1', 's2'])
} finally {
	await redis.del(stream)
	redis.close()
	await cleanup()
}
