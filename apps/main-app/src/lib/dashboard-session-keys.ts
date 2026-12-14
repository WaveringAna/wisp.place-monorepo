import type { SQL } from 'bun'
import type { SessionKeyRow, SessionKeyStore } from './dashboard-assertion'

interface Row {
	jkt: string
	device_hash: string
	kid: string
	created_at: number | string
	last_used_at: number | string
}

const fromRow = (row: Row): SessionKeyRow => ({
	jkt: row.jkt,
	deviceHash: row.device_hash,
	kid: row.kid,
	createdAt: Number(row.created_at),
	lastUsedAt: Number(row.last_used_at),
})

/** The dashboard's browser session keys, on the primary: every read decides whether to sign. */
export const createDashboardSessionKeyStore = (sql: SQL): SessionKeyStore => ({
	async find(jkt) {
		const [row] = await sql<Row[]>`
			SELECT jkt, device_hash, kid, created_at, last_used_at FROM dashboard_session_keys WHERE jkt = ${jkt}
		`
		return row ? fromRow(row) : null
	},

	async insert(row, maxPerDevice) {
		return await sql.begin(async (tx) => {
			const inserted = await tx`
				INSERT INTO dashboard_session_keys (jkt, device_hash, kid, created_at, last_used_at)
				VALUES (${row.jkt}, ${row.deviceHash}, ${row.kid}, ${row.createdAt}, ${row.lastUsedAt})
				ON CONFLICT (jkt) DO NOTHING
				RETURNING jkt
			`
			if (inserted.length === 0) return false
			await tx`
				DELETE FROM dashboard_session_keys
				WHERE jkt IN (
					SELECT jkt FROM dashboard_session_keys
					WHERE device_hash = ${row.deviceHash}
					ORDER BY last_used_at DESC, created_at DESC, jkt
					OFFSET ${maxPerDevice}
				)
			`
			return true
		})
	},

	async touch(jkt, now) {
		await sql`
			UPDATE dashboard_session_keys
			SET last_used_at = GREATEST(${now}, created_at + 1)
			WHERE jkt = ${jkt}
		`
	},

	async remove(jkt) {
		await sql`DELETE FROM dashboard_session_keys WHERE jkt = ${jkt}`
	},
})
