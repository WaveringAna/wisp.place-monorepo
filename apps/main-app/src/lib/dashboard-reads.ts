import type { AccountAddresses, AccountAddressRow } from '@wispplace/constants'
import { accountAddressesFromRows } from '@wispplace/constants'
import type { SQL } from 'bun'
import type { DatabaseReadCircuit } from './database-read-circuit'
import { createPresentationReadQueries } from './presentation-reads'
import { type Lsn, parseLsn, type ReplayWait } from './read-your-writes'

/** What a replica may say about an account's session: never the token set itself. */
export interface DashboardSessionStatus {
	/** Unix seconds after which the session row is expired. */
	expiresAt: number
	/** When the stored access token lapses, as the token set records it, or null when it does not say. */
	tokenExpiresAt: string | null
}

export interface DashboardWebhookSecret {
	name: string
	createdAt: string
	lastRotatedAt?: string
}

export interface DashboardWebhookEvent {
	rkey: string
	url: string
	event_kind: string
	event_did: string
	event_collection: string
	event_rkey: string
	cid: string | null
	status: string
	delivered_at: string
}

export interface DashboardPrivateSite {
	siteId: string
	name: string
	fileCount: number
	totalBytes: number
	expiresAt: Date | null
	createdAt: Date
	/** Shares neither revoked nor expired. */
	activeShares: number
}

const toDate = (value: string | Date): Date => (value instanceof Date ? value : new Date(value))
const toIsoString = (value: string | Date): string => toDate(value).toISOString()

/**
 * The dashboard's owner-scoped reads through the `wisp_dashboard_*` definer
 * functions, so the same statements run on a replica role with no table grants
 * and on the primary. Every DID argument comes from the authenticated session.
 */
export const createDashboardReadQueries = (sql: SQL) => ({
	getSessionStatus: async (did: string): Promise<DashboardSessionStatus | null> => {
		const rows = await sql<Array<{ expires_at: number | string; token_expires_at: string | null }>>`
			SELECT expires_at, token_expires_at FROM public.wisp_dashboard_session(${did})
		`
		const row = rows[0]
		return row ? { expiresAt: Number(row.expires_at), tokenExpiresAt: row.token_expires_at } : null
	},
	getAccountAddresses: async (did: string): Promise<AccountAddresses> =>
		accountAddressesFromRows(
			await sql<AccountAddressRow[]>`
				SELECT domain, sites_default, created_at, pinned_rkey FROM public.wisp_dashboard_site_addresses(${did})
			`,
		),
	listWebhookSecrets: async (did: string): Promise<DashboardWebhookSecret[]> => {
		const rows = await sql<Array<{ name: string; created_at: string | Date; last_rotated_at: string | Date | null }>>`
			SELECT name, created_at, last_rotated_at FROM public.wisp_dashboard_webhook_secrets(${did})
		`
		return rows.map((row) => ({
			name: row.name,
			createdAt: toIsoString(row.created_at),
			lastRotatedAt: row.last_rotated_at ? toIsoString(row.last_rotated_at) : undefined,
		}))
	},
	getWebhookEventHistory: async (ownerDid: string, limit = 100): Promise<DashboardWebhookEvent[]> =>
		await sql<DashboardWebhookEvent[]>`
			SELECT rkey, url, event_kind, event_did, event_collection, event_rkey, cid, status, delivered_at
			FROM public.wisp_dashboard_webhook_events(${ownerDid}, ${Math.trunc(limit)})
		`,
	listPrivateSites: async (ownerDid: string): Promise<DashboardPrivateSite[]> => {
		const rows = await sql<
			Array<{
				site_id: string
				name: string
				file_count: number | string
				total_bytes: number | string
				expires_at: string | Date | null
				created_at: string | Date
				active_shares: number | string
			}>
		>`
			SELECT site_id, name, file_count, total_bytes, expires_at, created_at, active_shares
			FROM public.wisp_dashboard_private_sites(${ownerDid})
		`
		return rows.map((row) => ({
			siteId: row.site_id,
			name: row.name,
			fileCount: Number(row.file_count),
			totalBytes: Number(row.total_bytes),
			expiresAt: row.expires_at === null ? null : toDate(row.expires_at),
			createdAt: toDate(row.created_at),
			activeShares: Number(row.active_shares),
		}))
	},
})

/** Both query sets bound to one pool. */
export const createDashboardPoolQueries = (sql: SQL) => ({
	presentation: createPresentationReadQueries(sql),
	dashboard: createDashboardReadQueries(sql),
})
export type DashboardPoolQueries = ReturnType<typeof createDashboardPoolQueries>

/** The reads one dashboard request makes, all answered from the same place. */
export interface DashboardReads {
	getSessionStatus(did: string): Promise<DashboardSessionStatus | null>
	getUserStatus(did: string): ReturnType<DashboardPoolQueries['presentation']['getUserStatus']>
	getSupporterStatus(did: string): Promise<boolean>
	getSitesWithDomainsForDid(did: string): ReturnType<DashboardPoolQueries['presentation']['getSitesWithDomainsByDid']>
	getDomainsForDid(did: string): ReturnType<DashboardPoolQueries['presentation']['getDomainsForDid']>
	getDomainsForSite(did: string, rkey: string): ReturnType<DashboardPoolQueries['presentation']['getDomainsBySite']>
	getAccountAddresses(did: string): Promise<AccountAddresses>
	listWebhookSecrets(did: string): Promise<DashboardWebhookSecret[]>
	getWebhookEventHistory(did: string): Promise<DashboardWebhookEvent[]>
	listPrivateSites(did: string): Promise<DashboardPrivateSite[]>
}

export interface DashboardReadRouter {
	/**
	 * Reads for one request. `minLsn` is the primary WAL position the browser
	 * last wrote at, from its read-your-writes cookie; null when it carries none.
	 */
	forRequest(minLsn: Lsn | null): DashboardReads
}

export interface DashboardReadRouterOptions {
	primary: DashboardPoolQueries
	/** Absent when no separate read endpoint is configured; then every read is a primary read. */
	replica?: DashboardPoolQueries
	circuit: Pick<DatabaseReadCircuit, 'health' | 'snapshot' | 'withRead'>
	replay: Pick<ReplayWait, 'reached'>
}

/**
 * Routes a request's reads to the replica when its circuit is healthy and it
 * has replayed the request's last write, and to the primary otherwise. The
 * choice is made once, at the first read, so a request never mixes a replica
 * read that waited with one that did not. A failing replica read still falls
 * back per call through the circuit.
 */
export const createDashboardReadRouter = ({
	primary,
	replica,
	circuit,
	replay,
}: DashboardReadRouterOptions): DashboardReadRouter => ({
	forRequest(minLsn) {
		let useReplica: Promise<boolean> | undefined
		const decide = async (): Promise<boolean> => {
			if (!replica) return false
			if ((await circuit.health()).mode !== 'healthy') return false
			return minLsn === null || (await replay.reached(minLsn))
		}

		const read = async <T>(
			operation: (queries: DashboardPoolQueries) => Promise<T>,
			needsGrant = false,
		): Promise<T> => {
			useReplica ??= decide()
			const replicaQueries = replica
			if (!replicaQueries || !(await useReplica)) return await operation(primary)
			// The functions exist on every replica the migration has reached, but
			// the role may not have been granted them yet.
			if (needsGrant && circuit.snapshot().dashboardReadsGranted !== true) return await operation(primary)
			return await circuit.withRead(
				() => operation(replicaQueries),
				() => operation(primary),
			)
		}

		return {
			getSessionStatus: (did) => read((q) => q.dashboard.getSessionStatus(did), true),
			getUserStatus: (did) => read((q) => q.presentation.getUserStatus(did)),
			getSupporterStatus: (did) => read((q) => q.presentation.isSupporter(did)),
			getSitesWithDomainsForDid: (did) => read((q) => q.presentation.getSitesWithDomainsByDid(did)),
			getDomainsForDid: (did) => read((q) => q.presentation.getDomainsForDid(did)),
			getDomainsForSite: (did, rkey) => read((q) => q.presentation.getDomainsBySite(did, rkey)),
			getAccountAddresses: (did) => read((q) => q.dashboard.getAccountAddresses(did), true),
			listWebhookSecrets: (did) => read((q) => q.dashboard.listWebhookSecrets(did), true),
			getWebhookEventHistory: (did) => read((q) => q.dashboard.getWebhookEventHistory(did), true),
			listPrivateSites: (did) => read((q) => q.dashboard.listPrivateSites(did), true),
		}
	},
})

/** The replica's replayed position, or for a read endpoint that is itself a primary, its current one. */
export const readReplayPosition = async (sql: SQL): Promise<Lsn | null> => {
	const rows = await sql<Array<{ lsn: string | null }>>`
		SELECT (CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_insert_lsn() END)::TEXT AS lsn
	`
	return parseLsn(rows[0]?.lsn)
}

/**
 * The primary's WAL insert position after this request's commits, for its
 * read-your-writes cookie. The insert position rather than the flushed one:
 * with asynchronous commit a commit record can be inserted but not yet flushed,
 * and a target short of it would let a replica read miss the write.
 */
export const readPrimaryWritePosition = async (sql: SQL): Promise<Lsn | null> => {
	const rows = await sql<Array<{ lsn: string | null }>>`SELECT pg_current_wal_insert_lsn()::TEXT AS lsn`
	return parseLsn(rows[0]?.lsn)
}
