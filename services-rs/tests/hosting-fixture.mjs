import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import { runDatabaseMigrations } from '../../apps/main-app/src/lib/migrations.ts'
import { computeCID } from '../../packages/@wispplace/atproto-utils/src/blob.ts'
import { LABELER_SCHEMA_STATEMENTS } from '../../packages/@wispplace/database/src/labeler-schema.ts'
import { casKey } from '../../packages/@wispplace/fs-utils/src/cas-key.ts'
import { S3StorageTier, TieredStorage } from '../../packages/@wispplace/tiered-storage/src/index.ts'

export const binary = './services-rs/target/release/hosting'
export const name = `first_${crypto.randomUUID().replaceAll('-', '')}`
const tmp = mkdtempSync('/tmp/wisp-first-')
const admin = new Bun.SQL('postgres://postgres@pg/postgres')
await admin.unsafe(`create database ${name}`)
const db = new Bun.SQL(`postgres://postgres@pg/${name}`)
const did = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa'
export const local = '127.0.0.1'
export const env = {
	PATH: process.env.PATH,
	HOME: tmp,
	NODE_ENV: 'test',
	PORT: '3456',
	CACHE_DIR: `${tmp}/cache`,
	DATABASE_URL: `postgres://postgres@pg/${name}`,
	BASE_HOST: 'wisp.test',
	TOKIO_WORKER_THREADS: '2',
	S3_BUCKET: 'parity-rust',
	S3_PREFIX: `${name}/`,
	S3_ENDPOINT: `http://${local}:9000`,
	S3_FORCE_PATH_STYLE: 'true',
	S3_REGION: 'us-east-1',
	AWS_ACCESS_KEY_ID: 'wisp-test',
	AWS_SECRET_ACCESS_KEY: 'only-local-test',
}

export async function setup() {
	await runDatabaseMigrations(db)
	for (const sql of LABELER_SCHEMA_STATEMENTS) await db.unsafe(sql)
	const cold = new S3StorageTier({
		bucket: env.S3_BUCKET,
		region: env.S3_REGION,
		prefix: env.S3_PREFIX,
		endpoint: env.S3_ENDPOINT,
		credentials: { accessKeyId: env.AWS_ACCESS_KEY_ID, secretAccessKey: env.AWS_SECRET_ACCESS_KEY },
	})
	const storage = new TieredStorage({
		tiers: { cold },
		compression: false,
		serialization: { serialize: async (b) => b, deserialize: async (b) => b },
	})
	async function put(path, mimeType, data) {
		const cid = computeCID(data),
			key = casKey({ path, mimeType, cid })
		await storage.set(key, data, { onlyTiers: ['cold'], metadata: { mimeType, sourceCid: cid } })
		return { cid, key }
	}
	async function publish(i, cids, keys) {
		const site = `s${i}`
		await db`insert into site_cache(did,rkey,record_cid,file_cids,file_objects) values(${did},${site},'c',${JSON.stringify(cids)}::text::jsonb,${JSON.stringify(keys)}::text::jsonb)`
		await db`insert into site_settings_cache(did,rkey,record_cid,headers) values(${did},${site},'s',${JSON.stringify([{ name: 'X-Site', value: site }])}::text::jsonb)`
		await db`insert into custom_domains(id,domain,did,rkey,verified) values(${i.toString(16).padStart(16, '0')},${`${site}.test`},${did},${site},true)`
	}
	return { put, publish }
}
export async function start(options = env, stdout = 'ignore') {
	const server = Bun.spawn(['taskset', '-c', '0,1', binary], { env: options, stdout, stderr: 'inherit' })
	try {
		const deadline = Date.now() + 15000
		while (
			!(await fetch(`http://${local}:${env.PORT}/health`)
				.then((r) => r.ok)
				.catch(() => false))
		) {
			assert(Date.now() < deadline && server.exitCode === null, 'server not healthy')
			await Bun.sleep(30)
		}
		return server
	} catch (error) {
		await stop(server)
		throw error
	}
}
export async function stop(server) {
	if (!server) return
	if (server.exitCode === null) server.kill('SIGTERM')
	assert.equal(await server.exited, 0)
}
export async function cleanup() {
	await db.close()
	await admin.unsafe(`drop database ${name}`)
	await admin.close()
	rmSync(tmp, { recursive: true, force: true })
}
