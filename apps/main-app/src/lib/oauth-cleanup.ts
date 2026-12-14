import type { SQL } from 'bun'
import { logger } from './logger'

type CleanupLogger = Pick<typeof logger, 'info' | 'debug' | 'error'>

/**
 * A PDS drops a confidential client's session after three months without a refresh, so a
 * dashboard session key unused for longer than that signs nothing any more.
 */
export const DASHBOARD_KEY_IDLE_S = 100 * 24 * 60 * 60
/** A key used once only is a sign-in that never finished (a PAR with no token exchange). */
export const DASHBOARD_KEY_ABANDONED_S = 24 * 60 * 60

/**
 * Delete expired OAuth sessions and states, and dashboard session keys nobody will use again.
 * Runs hourly on every instance, so a pass that deletes nothing logs at debug.
 */
export const deleteExpiredOAuthRows = async (
	sql: SQL,
	log: CleanupLogger = logger,
	now = Math.floor(Date.now() / 1000),
) => {
	try {
		const sessionsDeleted = await sql`
			DELETE FROM oauth_sessions WHERE expires_at < ${now}
		`
		const statesDeleted = await sql`
			DELETE FROM oauth_states WHERE expires_at IS NOT NULL AND expires_at < ${now}
		`
		const dashboardKeysDeleted = await sql`
			DELETE FROM dashboard_session_keys
			WHERE last_used_at < ${now - DASHBOARD_KEY_IDLE_S}
			   OR (last_used_at = created_at AND created_at < ${now - DASHBOARD_KEY_ABANDONED_S})
		`
		// Without RETURNING the result has no rows; count is the affected row count.
		const sessions = Number(sessionsDeleted.count ?? 0)
		const states = Number(statesDeleted.count ?? 0)
		const dashboardKeys = Number(dashboardKeysDeleted.count ?? 0)
		const message = `[Cleanup] Deleted ${sessions} expired sessions, ${states} expired states and ${dashboardKeys} unused dashboard session keys`
		if (sessions + states + dashboardKeys > 0) log.info(message)
		else log.debug(message)
		return { sessions, states, dashboardKeys }
	} catch (err) {
		log.error('[Cleanup] Failed to cleanup expired data', err)
		return { sessions: 0, states: 0, dashboardKeys: 0 }
	}
}
