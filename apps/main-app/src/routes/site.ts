import { Agent } from '@atproto/api'
import type { NodeOAuthClient } from '@atproto/oauth-client-node'
import { createLogger } from '@wispplace/observability'
import { removeSite } from '@wispplace/site-records'
import { Elysia } from 'elysia'
import { agentSiteRepo, logSiteRecordsWarning } from '../lib/public-upload'
import { SiteAddressError, type SiteAddresses } from '../lib/site-addresses'
import { isValidSiteName } from '../lib/site-name'
import { requireAuth, SESSION_COOKIE_NAME } from '../lib/wisp-auth'

const logger = createLogger('main-app')

/** Where a site answers, and forgetting that when the site goes. */
export type SiteRouteDeps = { siteAddresses: Pick<SiteAddresses, 'setSiteAddress' | 'forgetSite'> }

export const createSiteRoutes = (deps: SiteRouteDeps) => (client: NodeOAuthClient, cookieSecret: string) =>
	new Elysia({
		prefix: '/api/site',
		cookie: {
			secrets: cookieSecret,
			sign: [SESSION_COOKIE_NAME],
		},
	})
		.derive(async ({ cookie, request }) => {
			const auth = await requireAuth(client, cookie, request.headers.get('cookie'))
			return { auth }
		})
		/**
		 * DELETE /api/site/:rkey
		 * Success: { success: true, message }
		 * Failure: { success: false, error }
		 */
		.delete('/:rkey', async ({ params, auth, set }) => {
			const { rkey } = params

			if (!rkey) {
				set.status = 400
				return {
					success: false,
					error: 'Site rkey is required',
				}
			}

			try {
				const agent = new Agent((url, init) => auth.session.fetchHandler(url, init))
				const removed = await removeSite({
					repo: agentSiteRepo(agent, auth.did),
					siteName: rkey,
					onWarning: logSiteRecordsWarning,
				})
				logger.info(`[Site] Deleted site ${rkey} from PDS for ${auth.did}`, {
					subfsDeleted: removed.subfsDeleted,
					subfsFailed: removed.subfsFailed,
					settingsRemoved: removed.settingsRemoved,
				})

				try {
					await deps.siteAddresses.forgetSite(auth.did, rkey)
				} catch (err) {
					// The pin is harmless without its site; a new site with this rkey would inherit it.
					logger.warn('[Site] Could not drop the site address pin', { error: err })
				}

				logger.info(`[Site] Successfully deleted site ${rkey} for ${auth.did}`)

				return {
					success: true,
					message: 'Site deleted successfully',
				}
			} catch (err) {
				logger.error('[Site] Delete error', err)
				set.status = 500
				return {
					success: false,
					error: 'Failed to delete site',
				}
			}
		})
		/**
		 * GET /api/site/:rkey/settings
		 * Success: place.wisp.settings record or default settings object.
		 * Failure: { success: false, error }
		 */
		.get('/:rkey/settings', async ({ params, auth, set }) => {
			const { rkey } = params

			if (!rkey) {
				set.status = 400
				return {
					success: false,
					error: 'Site rkey is required',
				}
			}

			try {
				// Create agent with OAuth session
				const agent = new Agent((url, init) => auth.session.fetchHandler(url, init))

				// Fetch settings record
				try {
					const record = await agent.com.atproto.repo.getRecord({
						repo: auth.did,
						collection: 'place.wisp.settings',
						rkey: rkey,
					})

					if (record.data.value) {
						return record.data.value
					}
				} catch (err: any) {
					// Record doesn't exist, return defaults
					if (err?.error === 'RecordNotFound') {
						return {
							indexFiles: ['index.html'],
							cleanUrls: false,
							directoryListing: false,
						}
					}
					throw err
				}

				// Default settings
				return {
					indexFiles: ['index.html'],
					cleanUrls: false,
					directoryListing: false,
				}
			} catch (err) {
				logger.error('[Site] Get settings error', err)
				set.status = 500
				return {
					success: false,
					error: 'Failed to fetch settings',
				}
			}
		})
		/**
		 * POST /api/site/:rkey/settings
		 * Success: { success: true, uri, cid }
		 * Failure: { success: false, error }
		 */
		.post('/:rkey/settings', async ({ params, body, auth, set }) => {
			const { rkey } = params

			if (!rkey) {
				set.status = 400
				return {
					success: false,
					error: 'Site rkey is required',
				}
			}

			// Validate settings
			const settings = body as any

			// Ensure mutual exclusivity of routing modes
			const modes = [settings.spaMode, settings.directoryListing, settings.custom404].filter(Boolean)

			if (modes.length > 1) {
				set.status = 400
				return {
					success: false,
					error: 'Only one of spaMode, directoryListing, or custom404 can be enabled',
				}
			}

			try {
				// Create agent with OAuth session
				const agent = new Agent((url, init) => auth.session.fetchHandler(url, init))

				// Create or update settings record
				const record = await agent.com.atproto.repo.putRecord({
					repo: auth.did,
					collection: 'place.wisp.settings',
					rkey: rkey,
					record: {
						$type: 'place.wisp.settings',
						...settings,
					},
				})

				logger.info(`[Site] Saved settings for ${rkey} (${auth.did})`)

				return {
					success: true,
					uri: record.data.uri,
					cid: record.data.cid,
				}
			} catch (err) {
				logger.error('[Site] Save settings error', err)
				set.status = 500
				return {
					success: false,
					error: 'Failed to save settings',
				}
			}
		})
		/**
		 * POST /api/site/:rkey/address  body { domain: string | null }
		 * Pins the site to one of the caller's wisp subdomains; null follows the account default.
		 * Success: { siteRkey, address }  (address null only when the account holds no subdomain)
		 * Failure: { success: false, error } with 400 for a malformed domain, 404 for one that is not theirs.
		 */
		.post('/:rkey/address', async ({ params, body, auth, set }) => {
			const { rkey } = params
			const domain = (body as { domain?: unknown } | null)?.domain
			if (!isValidSiteName(rkey) || (domain !== null && typeof domain !== 'string')) {
				set.status = 400
				return { success: false, error: 'Expected { domain: string | null } for a valid site' }
			}

			try {
				const address = await deps.siteAddresses.setSiteAddress(auth.did, rkey, domain)
				return { siteRkey: rkey, address }
			} catch (err) {
				if (err instanceof SiteAddressError) {
					set.status = err.kind === 'not_found' ? 404 : 400
					return {
						success: false,
						error: err.kind === 'not_found' ? 'Not one of your wisp subdomains' : 'Not a wisp subdomain',
					}
				}
				logger.error('[Site] Set address error', err)
				set.status = 500
				return { success: false, error: 'Failed to set the site address' }
			}
		})
