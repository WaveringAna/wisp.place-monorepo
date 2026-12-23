// Run in the same disposable network as parity.mjs. Uses the compiled binaries, not Bun's TS loader.
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import { runDatabaseMigrations } from '../../apps/main-app/src/lib/migrations.ts'
import { computeCID } from '../../packages/@wispplace/atproto-utils/src/blob.ts'
import { LABELER_SCHEMA_STATEMENTS } from '../../packages/@wispplace/database/src/labeler-schema.ts'
import { casKey } from '../../packages/@wispplace/fs-utils/src/cas-key.ts'
import { DiskStorageTier, TieredStorage } from '../../packages/@wispplace/tiered-storage/src/index.ts'

const mode = process.argv[2]
assert(['bun', 'rust'].includes(mode))
const bin = mode === 'rust' ? './services-rs/target/release/hosting' : './hosting'
const name = 'bench_' + crypto.randomUUID().replaceAll('-', '')
const tmp = mkdtempSync('/tmp/wisp-load-')
const admin = new Bun.SQL('postgres://postgres@pg/postgres')
await admin.unsafe(`create database ${name}`)
const database = `postgres://postgres@pg/${name}`
const db = new Bun.SQL(database)
const env = {
	PATH: process.env.PATH,
	HOME: tmp,
	NODE_ENV: 'production',
	HOSTING_ALLOW_DISK_SOURCE: 'true',
	CACHE_DIR: tmp + '/disk',
	DATABASE_URL: database,
	PORT: '3456',
	REDIS_URL: 'redis://127.0.0.1:6379',
	BASE_HOST: 'wisp.test',
	TOKIO_WORKER_THREADS: '2',
}
const host = 'bench.wisp.test'
const url = 'http://127.0.0.1:3456'
const rotating = process.argv[3] === '--rotate'
const rotation = rotating
	? Array.from({ length: 256 }, (_, i) => [`assets/${i}.bin`, 'application/octet-stream', Buffer.alloc(65_536, i)])
	: []
const pages = [
	['index.html', 'text/html', Buffer.alloc(4096, 65)],
	['asset.bin', 'application/octet-stream', Buffer.alloc(65536, 66)],
]

async function seed() {
	await runDatabaseMigrations(db)
	for (const statement of LABELER_SCHEMA_STATEMENTS) await db.unsafe(statement)
	const disk = new DiskStorageTier({
		directory: env.CACHE_DIR,
		encodeColons: false,
		maxSizeBytes: rotating ? 1 << 25 : 1 << 24,
	})
	const storage = new TieredStorage({
		tiers: { cold: disk },
		compression: false,
		serialization: { serialize: async (b) => b, deserialize: async (b) => b },
	})
	const cids = {},
		objects = {}
	for (const [path, mimeType, data] of [...pages, ...rotation]) {
		const cid = computeCID(data),
			key = casKey({ path, mimeType, cid })
		await storage.set(key, data, { onlyTiers: ['cold'], metadata: { mimeType, sourceCid: cid } })
		cids[path] = cid
		objects[path] = key
	}
	for (let i = rotation.length; i < 998; i++) {
		cids[`assets/${i}.bin`] = cids['asset.bin']
		objects[`assets/${i}.bin`] = objects['asset.bin']
	}
	disk.dispose()
	const did = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa'
	await db`insert into site_cache(did,rkey,record_cid,file_cids,file_objects) values(${did},'demo','test',${JSON.stringify(cids)}::jsonb,${JSON.stringify(objects)}::jsonb)`
	await db`insert into domains(domain,did,rkey) values(${host},${did},'demo')`
}
async function verify(path, data) {
	const res = await fetch(url + '/' + path, { headers: { Host: host }, redirect: 'manual' })
	assert.equal(res.status, 200)
	assert.ok(Buffer.from(await res.arrayBuffer()).equals(data))
	return res.headers.get('x-cache-tier')
}
async function load(path, seconds, options = []) {
	const driver = Bun.spawn(
		[
			'taskset',
			'-c',
			'2,3',
			'wrk',
			'--latency',
			...options,
			'-t2',
			'-c64',
			'-d' + seconds + 's',
			'-H',
			'Host: ' + host,
			url + '/' + path,
		],
		{ stdout: 'pipe', stderr: 'inherit' },
	)
	const text = await new Response(driver.stdout).text()
	assert.equal(await driver.exited, 0)
	assert.doesNotMatch(text, /Socket errors|Non-2xx/)
	assert.match(text, /Requests\/sec:/)
	return text
}
async function report(path, text, pid) {
	const memory = (await Bun.file(`/proc/${pid}/status`).text()).match(/^Vm(?:HWM|RSS):.*$/gm)
	console.log(path, memory.join(' '), text)
}
let service
try {
	await seed()
	service = Bun.spawn(['taskset', '-c', '0,1', bin], { env, stdout: 'ignore', stderr: 'inherit' })
	const deadline = Date.now() + 10000
	while (
		!(await fetch(url + '/health')
			.then((r) => r.ok)
			.catch(() => false))
	) {
		assert.ok(Date.now() < deadline && service.exitCode === null, 'service not healthy')
		await Bun.sleep(50)
	}
	console.log(
		name,
		mode,
		await Bun.file(bin)
			.bytes()
			.then((b) => Bun.SHA256.hash(b, 'hex')),
	)
	if (rotating) {
		const script = `${tmp}/rotate.lua`
		// Build request strings outside wrk's timing loop. The threads start half a cycle apart.
		await Bun.write(
			script,
			`
            local offset = 0
            local requests = {}
            function setup(thread)
                thread:set("position", offset)
                offset = offset + ${rotation.length / 2}
            end
            function init(args)
                for i = 0, ${rotation.length - 1} do
                    requests[i] = wrk.format("GET", "/assets/" .. i .. ".bin")
                end
            end
            function request()
                position = (position + 1) % ${rotation.length}
                return requests[position]
            end
        `,
		)
		const verifyAll = async () => {
			for (const [path, , data] of rotation) assert.equal(await verify(path, data), 'cold')
		}
		await verifyAll()
		await load('', 2, ['-s', script])
		const text = await load('', 5, ['-s', script])
		await verifyAll()
		await report('rotating', text, service.pid)
	} else {
		for (const [path, , data] of pages) {
			await verify(path, data)
			await load(path, 2)
			assert.equal(await verify(path, data), path === 'index.html' ? 'hot' : 'cold')
			const text = await load(path, 5)
			await verify(path, data)
			await report(path, text, service.pid)
		}
	}
} finally {
	if (service) {
		service.kill('SIGTERM')
		const timer = setTimeout(() => service.kill('SIGKILL'), 15000)
		await service.exited
		clearTimeout(timer)
	}
	await db.close()
	await admin.unsafe(`drop database ${name}`)
	await admin.close()
	rmSync(tmp, { recursive: true, force: true })
}
assert.equal(service.exitCode, 0)
