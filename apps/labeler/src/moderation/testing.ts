import {
	LABELER_SCHEMA_STATEMENTS,
	MODERATION_SCHEMA_STATEMENTS,
	REPORT_SCHEMA_STATEMENTS,
	TAKEDOWN_SCHEMA_STATEMENTS,
} from '@wispplace/database'
import postgres from 'postgres'

/** What the moderation service reads and writes, in a postgres schema of its own. */
export async function openTestSchema(url: string) {
	const schema = `moderation_${Math.random().toString(36).slice(2, 10)}`
	const admin = postgres(url, { max: 1, onnotice: () => {} })
	await admin.unsafe(`CREATE SCHEMA ${schema}`)
	const sql = postgres(`${url}${url.includes('?') ? '&' : '?'}search_path=${schema}`, { max: 2, onnotice: () => {} })
	await sql.unsafe(`CREATE TABLE site_cache (did TEXT, rkey TEXT, record_cid TEXT, file_cids JSONB NOT NULL DEFAULT '{}',
		updated_at BIGINT, absent_since BIGINT, PRIMARY KEY (did, rkey))`)
	await sql.unsafe('CREATE TABLE domains (domain TEXT PRIMARY KEY, did TEXT, rkey TEXT)')
	await sql.unsafe('CREATE TABLE custom_domains (id TEXT, domain TEXT, did TEXT, rkey TEXT, verified BOOLEAN)')
	await sql.unsafe('CREATE TABLE cas_objects (key TEXT PRIMARY KEY, refs INTEGER NOT NULL DEFAULT 0)')
	for (const statement of [
		...LABELER_SCHEMA_STATEMENTS,
		...MODERATION_SCHEMA_STATEMENTS,
		...REPORT_SCHEMA_STATEMENTS,
		...TAKEDOWN_SCHEMA_STATEMENTS,
	])
		await sql.unsafe(statement)
	return {
		sql,
		async empty() {
			const tables = await sql<{ name: string }[]>`SELECT tablename AS name FROM pg_tables WHERE schemaname = ${schema}`
			await sql.unsafe(`TRUNCATE ${tables.map((table) => table.name).join(', ')}`)
		},
		async close() {
			await sql.end()
			await admin.unsafe(`DROP SCHEMA ${schema} CASCADE`)
			await admin.end()
		},
	}
}
