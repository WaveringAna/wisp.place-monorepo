import type { SQL } from 'bun'
import type { DatabaseReadProbeResult } from './database-read-circuit'
import { assessDatabaseReadReplication } from './database-read-replication'
import { DASHBOARD_READ_FUNCTIONS } from './migrations'
import { type Lsn, parseLsn } from './read-your-writes'

type ReadEndpointProbeRow = {
	transaction_read_only: boolean | string
	sensitive_data_restricted: boolean | string
	write_privileges_restricted: boolean | string
	in_recovery: boolean | string
	received_lsn: string | null
	replayed_lsn: string | null
	last_replay_at_ms: number | string | null
	receiver_streaming: boolean | string | null
	receiver_last_message_receipt_at_ms: number | string | null
	observed_at_ms: number | string
	dashboard_reads_granted: boolean | string | null
}

const asBoolean = (value: boolean | string): boolean => value === true || value === 'true' || value === 't'
const asFiniteNumberOrNull = (value: number | string | null): number | null => {
	if (value === null) return null
	const parsed = Number(value)
	return Number.isFinite(parsed) ? parsed : null
}

export interface ReadEndpointProbeOptions {
	/** The read endpoint's pool, under the role DATABASE_READ_URL names. */
	sql: SQL
	timeoutMs: number
	receiverFreshnessMs: number
	/** The replayed position the probe saw, for the read-your-writes wait. */
	onReplayed?: (lsn: Lsn | null) => void
}

/**
 * One bounded probe of the read endpoint: its session is read-only, its role
 * can read only the presentation tables and write none, how far replay lags,
 * and whether the role may execute the dashboard read functions.
 */
export const createReadEndpointProbe =
	({ sql, timeoutMs, receiverFreshnessMs, onReplayed }: ReadEndpointProbeOptions) =>
	async (): Promise<DatabaseReadProbeResult> => {
		const query = sql<ReadEndpointProbeRow[]>`
		SELECT
			(current_setting('transaction_read_only', true) = 'on') AS transaction_read_only,
			NOT EXISTS (
				SELECT 1
				FROM pg_catalog.pg_class relation
				JOIN pg_catalog.pg_namespace schema ON schema.oid = relation.relnamespace
				WHERE schema.nspname = 'public'
					AND relation.relkind IN ('r', 'p', 'v', 'm', 'f')
					AND relation.relname NOT IN ('domains', 'custom_domains', 'site_cache', 'supporter')
					AND (
						has_table_privilege(current_user, relation.oid, 'SELECT')
						OR has_any_column_privilege(current_user, relation.oid, 'SELECT')
					)
			) AS sensitive_data_restricted,
			NOT EXISTS (
				SELECT 1
				FROM pg_catalog.pg_class relation
				JOIN pg_catalog.pg_namespace schema ON schema.oid = relation.relnamespace
				WHERE schema.nspname = 'public'
					AND relation.relkind IN ('r', 'p', 'v', 'm', 'f')
					AND (
						has_table_privilege(current_user, relation.oid, 'INSERT')
						OR has_table_privilege(current_user, relation.oid, 'UPDATE')
						OR has_table_privilege(current_user, relation.oid, 'DELETE')
						OR has_table_privilege(current_user, relation.oid, 'TRUNCATE')
						OR has_table_privilege(current_user, relation.oid, 'REFERENCES')
						OR has_table_privilege(current_user, relation.oid, 'TRIGGER')
						OR has_any_column_privilege(current_user, relation.oid, 'INSERT')
						OR has_any_column_privilege(current_user, relation.oid, 'UPDATE')
					)
			) AS write_privileges_restricted,
			pg_is_in_recovery() AS in_recovery,
			pg_last_wal_receive_lsn()::TEXT AS received_lsn,
			pg_last_wal_replay_lsn()::TEXT AS replayed_lsn,
			EXTRACT(EPOCH FROM pg_last_xact_replay_timestamp()) * 1000 AS last_replay_at_ms,
			receiver.receiver_streaming AS receiver_streaming,
			EXTRACT(EPOCH FROM receiver.last_message_receipt_at) * 1000 AS receiver_last_message_receipt_at_ms,
			EXTRACT(EPOCH FROM clock_timestamp()) * 1000 AS observed_at_ms,
			(
				SELECT bool_and(COALESCE(has_function_privilege(to_regprocedure(signature)::oid, 'EXECUTE'), false))
				FROM unnest(string_to_array(${DASHBOARD_READ_FUNCTIONS.join(';')}, ';')) AS signature
			) AS dashboard_reads_granted
		FROM (SELECT 1) AS probe
		LEFT JOIN LATERAL public.wisp_replica_receiver_status() AS receiver ON true
	`
		let timeout: ReturnType<typeof setTimeout> | undefined
		const timeoutResult = new Promise<never>((_, reject) => {
			timeout = setTimeout(() => {
				try {
					query.cancel()
				} catch {
					// The circuit only needs the bounded timeout; never expose a driver error.
				}
				reject(new Error('Database read endpoint probe timed out'))
			}, timeoutMs)
		})

		try {
			const rows = await Promise.race([query, timeoutResult])
			const row = rows[0]
			if (!row) throw new Error('Database read endpoint probe returned no rows')

			const inRecovery = asBoolean(row.in_recovery)
			const replication = assessDatabaseReadReplication(
				{
					inRecovery,
					receivedLsn: row.received_lsn,
					replayedLsn: row.replayed_lsn,
					lastReplayAtMs: asFiniteNumberOrNull(row.last_replay_at_ms),
					receiverStreaming: row.receiver_streaming === null ? false : asBoolean(row.receiver_streaming),
					receiverLastMessageReceiptAtMs: asFiniteNumberOrNull(row.receiver_last_message_receipt_at_ms),
				},
				asFiniteNumberOrNull(row.observed_at_ms) ?? Date.now(),
				receiverFreshnessMs,
			)
			onReplayed?.(parseLsn(row.replayed_lsn))
			return {
				transactionReadOnly: asBoolean(row.transaction_read_only),
				sensitiveDataRestricted: asBoolean(row.sensitive_data_restricted),
				writePrivilegesRestricted: asBoolean(row.write_privileges_restricted),
				inRecovery,
				replicationReceiverHealthy: replication.replicationReceiverHealthy,
				replayLagMs: replication.replayLagMs,
				dashboardReadsGranted: row.dashboard_reads_granted === null ? false : asBoolean(row.dashboard_reads_granted),
			}
		} finally {
			if (timeout) clearTimeout(timeout)
		}
	}
