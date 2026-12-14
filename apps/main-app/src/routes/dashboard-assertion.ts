import { Elysia } from 'elysia'
import { type DashboardAssertions, MAX_ASSERTION_BODY_BYTES } from '../lib/dashboard-assertion'
import { DASHBOARD_ASSERTION_PATH } from '../lib/dashboard-config'

/** Names the browser to the assertion backend; only sent to the endpoint's own path. */
export const DASHBOARD_DEVICE_COOKIE = 'wisp_dashboard_device'
const DEVICE_COOKIE_MAX_AGE_S = 2 * 365 * 24 * 60 * 60

export interface DashboardAssertionRouteDeps {
	/** Null where the dashboard is a public client: then nothing answers at the endpoint. */
	assertions: DashboardAssertions | null
	/** A stable key for the client's address, for rate limiting. */
	clientAddress: (request: Request) => string
	/** Mark the device cookie Secure; everywhere but a plain-http devnet. */
	secureCookie: boolean
}

const cookieValue = (header: string | null, name: string): string | null => {
	for (const part of header?.split(';') ?? []) {
		const [key, ...rest] = part.trim().split('=')
		if (key === name) return rest.join('=') || null
	}
	return null
}

/** The body, or null when it is longer than any request this endpoint expects. */
const readBoundedBody = async (request: Request): Promise<string | null> => {
	const declared = Number(request.headers.get('content-length') ?? '0')
	if (declared > MAX_ASSERTION_BODY_BYTES) return null
	const reader = request.body?.getReader()
	if (!reader) return ''
	const chunks: Uint8Array[] = []
	let total = 0
	for (;;) {
		const { done, value } = await reader.read()
		if (done) break
		total += value.byteLength
		if (total > MAX_ASSERTION_BODY_BYTES) {
			await reader.cancel()
			return null
		}
		chunks.push(value)
	}
	return Buffer.concat(chunks).toString('utf8')
}

/**
 * POST /oauth/dashboard-client-assertion: a thin adapter from HTTP to lib/dashboard-assertion.ts.
 * Same-origin only, so it sends no CORS headers; every answer is `no-store`.
 */
export const createDashboardAssertionRoutes = ({
	assertions,
	clientAddress,
	secureCookie,
}: DashboardAssertionRouteDeps) => {
	const routes = new Elysia()
	if (!assertions) return routes

	return routes.post(
		DASHBOARD_ASSERTION_PATH,
		async ({ request }) => {
			const headers = new Headers({ 'Cache-Control': 'no-store', 'Content-Type': 'application/json' })
			const body = await readBoundedBody(request)
			if (body === null) {
				return new Response(JSON.stringify({ error: 'invalid_request', message: 'The request body is too large.' }), {
					status: 400,
					headers,
				})
			}
			const outcome = await assertions.handle({
				origin: request.headers.get('origin'),
				dpop: request.headers.get('dpop'),
				body,
				deviceCookie: cookieValue(request.headers.get('cookie'), DASHBOARD_DEVICE_COOKIE),
				clientAddress: clientAddress(request),
			})
			// Set again on every success: the expiry slides, and a browser that refreshes keeps its cookie.
			if (outcome.status === 200 && 'deviceCookie' in outcome) {
				const attributes = [
					`${DASHBOARD_DEVICE_COOKIE}=${outcome.deviceCookie}`,
					`Path=${DASHBOARD_ASSERTION_PATH}`,
					`Max-Age=${DEVICE_COOKIE_MAX_AGE_S}`,
					'HttpOnly',
					'SameSite=Strict',
					...(secureCookie ? ['Secure'] : []),
				]
				headers.append('Set-Cookie', attributes.join('; '))
			}
			return new Response(JSON.stringify(outcome.body), { status: outcome.status, headers })
		},
		{ parse: 'none' },
	)
}
