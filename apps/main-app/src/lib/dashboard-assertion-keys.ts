import type { JoseKey } from '@atproto/jwk-jose'
import type { AssertionKey, AssertionKeyset } from './dashboard-assertion'

/**
 * The dashboard's assertions are signed with the keys main-app's own OAuth client uses, in the
 * same signing order, so the one /jwks.json covers both clients. A key without a kid cannot sign
 * an assertion (a PDS requires the kid), so it is left out.
 */
export const joseAssertionKeyset =
	(currentKeys: () => Promise<readonly JoseKey[]>): AssertionKeyset =>
	async () =>
		(await currentKeys()).flatMap((key): AssertionKey[] => {
			const kid = key.kid
			if (!kid) return []
			return [{ kid, sign: (payload) => key.createJwt({ alg: 'ES256', typ: 'JWT', kid }, payload) }]
		})
