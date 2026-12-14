import { describe, expect, test } from 'bun:test'
import {
	DASHBOARD_CLIENT_SCOPE,
	dashboardClientId,
	dashboardClientIsConfidential,
	dashboardClientMetadata,
	resolveDashboardConfig,
} from './dashboard-config'
import { resolveServiceIdentity } from './service-did'

const PRODUCTION = {}
const DEVNET = {
	LOCAL_DEV: 'true',
	PORT: '8000',
	SERVICE_DID: 'did:web:localhost%3A8000',
	WISP_HANDLE_RESOLVER_URL: 'http://localhost:3300/xrpc/com.atproto.identity.resolveHandle',
	WISP_PLC_DIRECTORY_URL: 'http://127.0.0.1:2582',
}

describe('dashboard config', () => {
	test('production names the metadata document as the client and asks by permission set', () => {
		const config = resolveDashboardConfig(PRODUCTION, resolveServiceIdentity(PRODUCTION))
		expect(config.serviceDid).toBe('did:web:wisp.place')
		expect(config.oauth.clientId).toBe('https://wisp.place/oauth/dashboard-client-metadata.json')
		expect(config.oauth.redirectUri).toBe('https://wisp.place/editor/signed-in')
		expect(config.oauth.scope).toContain('include:place.wisp.authFullAccess')
		expect(config.oauth.legacyScope).not.toContain('include:')
		expect(config.oauth.legacyScope).toContain('repo:place.wisp.fs')
		expect(config.identity).toEqual({ handleResolverUrl: 'https://slingshot.microcosm.blue', plcDirectoryUrl: null })
		expect(config.sitesHost).toBe('sites.wisp.place')
		expect(config.scheme).toBe('https')
	})

	test('a devnet gets a loopback client on 127.0.0.1 that states its redirect and scopes in its id', () => {
		const config = resolveDashboardConfig(DEVNET, resolveServiceIdentity(DEVNET))
		const id = new URL(config.oauth.clientId)
		expect(id.origin).toBe('http://localhost')
		expect(id.searchParams.get('redirect_uri')).toBe('http://127.0.0.1:8000/editor/signed-in')
		expect(id.searchParams.get('scope')).toBe(DASHBOARD_CLIENT_SCOPE)
		expect(config.oauth.redirectUri).toBe('http://127.0.0.1:8000/editor/signed-in')
		expect(config.serviceDid).toBe('did:web:localhost%3A8000')
		expect(config.identity).toEqual({
			handleResolverUrl: 'http://localhost:3300',
			plcDirectoryUrl: 'http://127.0.0.1:2582',
		})
		expect(config.scheme).toBe('http')
	})

	test('every scope the dashboard asks for is one the client declared', () => {
		const declared = new Set(DASHBOARD_CLIENT_SCOPE.split(' '))
		const config = resolveDashboardConfig(PRODUCTION, resolveServiceIdentity(PRODUCTION))
		for (const value of [...config.oauth.scope.split(' '), ...config.oauth.legacyScope.split(' ')]) {
			expect(declared.has(value)).toBe(true)
		}
	})

	test('in production the metadata document is a confidential web client bound to the callback path', () => {
		const metadata = dashboardClientMetadata({ DOMAIN: 'https://wisp.place/' })
		expect(metadata.client_id).toBe(dashboardClientId({ DOMAIN: 'https://wisp.place/' }))
		expect(metadata.client_id).toBe('https://wisp.place/oauth/dashboard-client-metadata.json')
		expect(metadata.redirect_uris).toEqual(['https://wisp.place/editor/signed-in'])
		expect(metadata).toMatchObject({
			token_endpoint_auth_method: 'private_key_jwt',
			token_endpoint_auth_signing_alg: 'ES256',
			jwks_uri: 'https://wisp.place/jwks.json',
		})
		expect(metadata.dpop_bound_access_tokens).toBe(true)
		expect(metadata.scope).toBe(DASHBOARD_CLIENT_SCOPE)
		const config = resolveDashboardConfig({ DOMAIN: 'https://wisp.place/' }, resolveServiceIdentity(PRODUCTION))
		expect(config.oauth.assertionEndpoint).toBe('https://wisp.place/oauth/dashboard-client-assertion')
		expect(dashboardClientIsConfidential(PRODUCTION)).toBe(true)
	})

	test('WISP_DASHBOARD_PUBLIC_CLIENT turns production back into a public client with no assertion endpoint', () => {
		const env = { WISP_DASHBOARD_PUBLIC_CLIENT: 'true' }
		const metadata = dashboardClientMetadata(env)
		expect(metadata.token_endpoint_auth_method).toBe('none')
		expect(metadata).not.toHaveProperty('jwks_uri')
		expect(metadata).not.toHaveProperty('token_endpoint_auth_signing_alg')
		expect(resolveDashboardConfig(env, resolveServiceIdentity(env)).oauth.assertionEndpoint).toBeNull()
		expect(dashboardClientIsConfidential(env)).toBe(false)
		// Only the exact value switches it.
		expect(dashboardClientIsConfidential({ WISP_DASHBOARD_PUBLIC_CLIENT: '1' })).toBe(true)
	})

	test('a devnet is always public, whatever the switch says', () => {
		for (const env of [DEVNET, { ...DEVNET, WISP_DASHBOARD_PUBLIC_CLIENT: 'false' }]) {
			expect(dashboardClientIsConfidential(env)).toBe(false)
			expect(resolveDashboardConfig(env, resolveServiceIdentity(env)).oauth.assertionEndpoint).toBeNull()
		}
	})
})
