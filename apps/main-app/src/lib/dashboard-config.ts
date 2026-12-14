import {
	buildWispScopes,
	MARQUE_DNS_SETUP_SCOPES,
	TANGLED_PREVIEW_SETUP_SCOPES,
	WISP_DASHBOARD_PERMISSION_SETS,
} from '@wispplace/constants'
import type { DashboardConfig } from '@wispplace/constants/dashboard-config'
import type { ServiceIdentity } from './service-did'

/**
 * The browser dashboard is its own OAuth client: sessions live in the browser and every PDS
 * request leaves from there, so a PDS only ever sees its user's own address, never wisp's servers.
 * This module is what main-app tells that client about itself, as a pure function of the environment.
 */

/** Where an account's server sends the browser back to; the dashboard finishes the sign-in there. */
export const DASHBOARD_REDIRECT_PATH = '/editor/signed-in'
export const DASHBOARD_CLIENT_METADATA_PATH = '/oauth/dashboard-client-metadata.json'
/** Signs the client assertions that make the dashboard a confidential client; see lib/dashboard-assertion.ts. */
export const DASHBOARD_ASSERTION_PATH = '/oauth/dashboard-client-assertion'
/** The keyset main-app publishes; the dashboard's assertions are signed with the same keys. */
const JWKS_PATH = '/jwks.json'

const PUBLIC_HANDLE_RESOLVER = 'https://slingshot.microcosm.blue'

const wispScopes = buildWispScopes([...WISP_DASHBOARD_PERMISSION_SETS])

/**
 * Every scope value the dashboard may ever ask for. A server refuses a requested value the client
 * did not declare, so both ways of asking (permission sets, and the same permissions spelled out)
 * are declared, along with the two add-ons asked for only when someone connects tangled CI or a
 * marque.at domain.
 */
export const DASHBOARD_CLIENT_SCOPE = [
	wispScopes.metadata,
	...TANGLED_PREVIEW_SETUP_SCOPES,
	...MARQUE_DNS_SETUP_SCOPES,
].join(' ')

type Environment = Record<string, string | undefined>

const isLocalDev = (env: Environment) => env.LOCAL_DEV === 'true'

/**
 * Whether the dashboard signs in as a confidential client, whose sessions a PDS keeps for months
 * rather than two weeks. Always in production, unless `WISP_DASHBOARD_PUBLIC_CLIENT=true` turns
 * it back into a public client (confidential mode can only be tried for real in production).
 * Never on a devnet: a loopback client may only be public.
 */
export const dashboardClientIsConfidential = (env: Environment): boolean =>
	!isLocalDev(env) && env.WISP_DASHBOARD_PUBLIC_CLIENT !== 'true'

/** The origin the dashboard is opened at. A loopback client must use the IP: servers refuse `localhost` redirects (RFC 8252). */
export const dashboardOrigin = (env: Environment): string =>
	isLocalDev(env)
		? `http://127.0.0.1:${env.PORT ?? '8000'}`
		: (env.DOMAIN ?? `https://${env.BASE_DOMAIN || 'wisp.place'}`).replace(/\/+$/, '')

/**
 * The client's id. In production it is the URL of its metadata document. A local devnet cannot
 * fetch one from an https origin, so the client is a loopback one, which states its redirect and
 * scopes in the id itself.
 */
export function dashboardClientId(env: Environment): string {
	const origin = dashboardOrigin(env)
	if (!isLocalDev(env)) return `${origin}${DASHBOARD_CLIENT_METADATA_PATH}`
	const params = new URLSearchParams({
		redirect_uri: `${origin}${DASHBOARD_REDIRECT_PATH}`,
		scope: DASHBOARD_CLIENT_SCOPE,
	})
	return `http://localhost?${params}`
}

/** The metadata document a production authorization server fetches from the client id. */
export const dashboardClientMetadata = (env: Environment) => {
	const origin = dashboardOrigin(env)
	// A browser cannot keep a secret, so a public client is limited in how long its sign-in may be
	// refreshed. A confidential one proves itself with assertions main-app signs for it.
	const authentication = dashboardClientIsConfidential(env)
		? {
				token_endpoint_auth_method: 'private_key_jwt',
				token_endpoint_auth_signing_alg: 'ES256',
				jwks_uri: `${origin}${JWKS_PATH}`,
			}
		: { token_endpoint_auth_method: 'none' }
	return {
		client_id: dashboardClientId(env),
		client_name: 'wisp.place',
		client_uri: origin,
		logo_uri: `${origin}/android-chrome-512x512.png`,
		policy_uri: `${origin}/privacy`,
		redirect_uris: [`${origin}${DASHBOARD_REDIRECT_PATH}`],
		grant_types: ['authorization_code', 'refresh_token'],
		response_types: ['code'],
		application_type: 'web',
		...authentication,
		scope: DASHBOARD_CLIENT_SCOPE,
		dpop_bound_access_tokens: true,
	}
}

/** The assertion endpoint's absolute URL, which is also the `htu` of the proofs sent to it; null for a public client. */
export const dashboardAssertionEndpoint = (env: Environment): string | null =>
	dashboardClientIsConfidential(env) ? `${dashboardOrigin(env)}${DASHBOARD_ASSERTION_PATH}` : null

/** `…/xrpc/com.atproto.identity.resolveHandle` as main-app is configured with it, down to the service it names. */
const resolverService = (url: string | undefined): string => {
	if (!url) return PUBLIC_HANDLE_RESOLVER
	const parsed = new URL(url)
	return `${parsed.origin}${parsed.pathname.replace(/\/xrpc\/.*$/, '').replace(/\/+$/, '')}`
}

export function resolveDashboardConfig(env: Environment, service: ServiceIdentity): DashboardConfig {
	const origin = dashboardOrigin(env)
	const baseHost = env.BASE_DOMAIN || 'wisp.place'
	return {
		serviceDid: service.did,
		baseHost,
		sitesHost: `sites.${baseHost}`,
		scheme: isLocalDev(env) ? 'http' : 'https',
		oauth: {
			clientId: dashboardClientId(env),
			redirectUri: `${origin}${DASHBOARD_REDIRECT_PATH}`,
			scope: wispScopes.preferred,
			legacyScope: wispScopes.legacy,
			assertionEndpoint: dashboardAssertionEndpoint(env),
		},
		identity: {
			handleResolverUrl: resolverService(env.WISP_HANDLE_RESOLVER_URL),
			plcDirectoryUrl: env.WISP_PLC_DIRECTORY_URL || null,
		},
		signupPds: env.SIGNUP_PDS ?? 'pds.wisp.place',
		previews: {
			host: env.PREVIEW_HOST?.trim().toLowerCase() || null,
			botUrl: (env.PREVIEW_BOT_URL || 'https://preview-bot.wisp.place').replace(/\/$/, ''),
		},
	}
}
