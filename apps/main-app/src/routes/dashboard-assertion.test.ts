import { describe, expect, test } from 'bun:test'
import type { DashboardAssertionRequest, DashboardAssertions } from '../lib/dashboard-assertion'
import { createDashboardAssertionRoutes, DASHBOARD_DEVICE_COOKIE } from './dashboard-assertion'

// The route only carries HTTP to lib/dashboard-assertion.ts and back; the core has its own tests.

const URL = 'https://wisp.place/oauth/dashboard-client-assertion'

const recording = (answer: Awaited<ReturnType<DashboardAssertions['handle']>>) => {
	const seen: DashboardAssertionRequest[] = []
	const assertions: DashboardAssertions = {
		handle: async (request) => {
			seen.push(request)
			return answer
		},
	}
	return { assertions, seen }
}

const post = (headers: Record<string, string> = {}, body = '{"aud":"https://pds.example.com"}') =>
	new Request(URL, {
		method: 'POST',
		headers: {
			origin: 'https://wisp.place',
			dpop: 'proof',
			'content-type': 'application/json',
			'x-forwarded-for': '198.51.100.7',
			...headers,
		},
		body,
	})

describe('dashboard assertion route', () => {
	test('hands the request to the core and sets a new device cookie on the endpoint path only', async () => {
		const { assertions, seen } = recording({ status: 200, body: { assertion: 'jwt' }, deviceCookie: 'c'.repeat(43) })
		const routes = createDashboardAssertionRoutes({
			assertions,
			clientAddress: (request) => `addr:${request.headers.get('x-forwarded-for')}`,
			secureCookie: true,
		})
		const response = await routes.handle(post({ cookie: `other=1; ${DASHBOARD_DEVICE_COOKIE}=${'d'.repeat(43)}` }))
		expect(response.status).toBe(200)
		expect(await response.json()).toEqual({ assertion: 'jwt' })
		expect(response.headers.get('cache-control')).toBe('no-store')
		expect(response.headers.get('access-control-allow-origin')).toBeNull()
		expect(response.headers.get('set-cookie')).toBe(
			`${DASHBOARD_DEVICE_COOKIE}=${'c'.repeat(43)}; Path=/oauth/dashboard-client-assertion; Max-Age=63072000; HttpOnly; SameSite=Strict; Secure`,
		)
		expect(seen).toEqual([
			{
				origin: 'https://wisp.place',
				dpop: 'proof',
				body: '{"aud":"https://pds.example.com"}',
				deviceCookie: 'd'.repeat(43),
				clientAddress: 'addr:198.51.100.7',
			},
		])
	})

	test('a known key gets the presented cookie set again with the same attributes', async () => {
		const presented = 'p'.repeat(43)
		const { assertions } = recording({ status: 200, body: { assertion: 'jwt' }, deviceCookie: presented })
		const routes = createDashboardAssertionRoutes({ assertions, clientAddress: () => 'a', secureCookie: true })
		const response = await routes.handle(post({ cookie: `${DASHBOARD_DEVICE_COOKIE}=${presented}` }))
		expect(response.status).toBe(200)
		expect(response.headers.get('set-cookie')).toBe(
			`${DASHBOARD_DEVICE_COOKIE}=${presented}; Path=/oauth/dashboard-client-assertion; Max-Age=63072000; HttpOnly; SameSite=Strict; Secure`,
		)
	})

	test('passes refusals through as json, never with a cookie', async () => {
		for (const [status, error] of [
			[400, 'invalid_dpop_proof'],
			[403, 'device_mismatch'],
			[409, 'key_retired'],
			[429, 'rate_limited'],
		] as const) {
			const { assertions } = recording({ status, body: { error, message: 'Sign in again.' } })
			const routes = createDashboardAssertionRoutes({ assertions, clientAddress: () => 'a', secureCookie: false })
			const response = await routes.handle(post({ cookie: `${DASHBOARD_DEVICE_COOKIE}=${'p'.repeat(43)}` }))
			expect(response.status).toBe(status)
			expect(await response.json()).toEqual({ error, message: 'Sign in again.' })
			expect(response.headers.get('set-cookie')).toBeNull()
			expect(response.headers.get('cache-control')).toBe('no-store')
		}
	})

	test('refuses an oversized body without reading it into the core', async () => {
		const { assertions, seen } = recording({ status: 200, body: { assertion: 'jwt' }, deviceCookie: 'c'.repeat(43) })
		const routes = createDashboardAssertionRoutes({ assertions, clientAddress: () => 'a', secureCookie: true })
		const response = await routes.handle(post({}, JSON.stringify({ aud: 'x'.repeat(5000) })))
		expect(response.status).toBe(400)
		expect((await response.json()).error).toBe('invalid_request')
		expect(seen).toHaveLength(0)
	})

	test('answers nothing where the dashboard is a public client', async () => {
		const routes = createDashboardAssertionRoutes({ assertions: null, clientAddress: () => 'a', secureCookie: true })
		expect((await routes.handle(post())).status).toBe(404)
	})
})
