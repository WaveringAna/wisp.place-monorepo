import { afterEach, describe, expect, spyOn, test } from 'bun:test'
import { logger } from '../lib/logger'
import { MAX_REPORT_BODY_BYTES, REPORT_LIMITS, type Report } from '../lib/reports'
import { createReportRoutes } from './report'

const PAGE = await Bun.file(new URL('../../public/report.html', import.meta.url)).text()
const form = {
	id: '6f9619ff-8b86-4d01-b42d-00cf4fc964ff',
	url: 'https://bad.wisp.place/',
	kind: 'scam',
	note: 'secret',
}

const setup = (save?: (report: Report) => Promise<string | null>, perAddress?: number) => {
	const saved: Report[] = []
	const clock = { now: 1000 }
	const routes = createReportRoutes({
		page: async () => PAGE,
		save:
			save ??
			(async (report) => {
				saved.push(report)
				return 'R-2345-6789'
			}),
		clientAddress: (request) => request.headers.get('x-forwarded-for') ?? 'none',
		perAddress,
		now: () => clock.now,
	})
	const send = (body: unknown, headers: Record<string, string> = {}) =>
		routes.handle(
			new Request('https://wisp.place/report', {
				method: 'POST',
				headers: { 'content-type': 'application/json', 'x-forwarded-for': '198.51.100.7', ...headers },
				body: typeof body === 'string' ? body : JSON.stringify(body),
			}),
		)
	return { routes, send, saved, clock }
}

const logs = [spyOn(logger, 'error'), spyOn(logger, 'warn'), spyOn(logger, 'info')]
afterEach(() => {
	for (const log of logs) log.mockClear()
})

describe('report route', () => {
	test('serves the page, and answers a report with its number only', async () => {
		const { routes, send, saved } = setup()
		const page = await routes.handle(new Request('https://wisp.place/report'))
		expect(page.headers.get('content-type')).toContain('text/html')
		const response = await send(form)
		expect(response.status).toBe(201)
		expect(await response.json()).toEqual({ number: 'R-2345-6789' })
		expect(response.headers.get('cache-control')).toBe('no-store')
		expect(saved).toHaveLength(1)
		// Nothing about who sent it reaches the row.
		expect(JSON.stringify(saved)).not.toContain('198.51.100.7')
	})

	test('names the field to fix, and saves nothing', async () => {
		const { send, saved } = setup()
		const response = await send({ ...form, url: '' })
		expect(response.status).toBe(400)
		expect(await response.json()).toEqual({ field: 'url', message: 'Please tell us where it is.' })
		expect((await send('{')).status).toBe(400)
		expect((await send('url=x', { 'content-type': 'application/x-www-form-urlencoded' })).status).toBe(415)
		expect((await send({ ...form, note: 'x'.repeat(MAX_REPORT_BODY_BYTES) })).status).toBe(413)
		expect(saved).toHaveLength(0)
	})

	test('the longest report the form allows fits', async () => {
		const { send, saved } = setup()
		const most = (field: keyof typeof REPORT_LIMITS) => '漢'.repeat(REPORT_LIMITS[field])
		const url = `a.example/${'漢'.repeat(REPORT_LIMITS.url - 10)}`
		const answers = { which: most('which'), why: most('why'), reach: most('reach'), sign: most('sign') }
		const response = await send({
			...form,
			...answers,
			url,
			note: most('note'),
			kind: 'intimate',
			who: 'for',
			noconsent: true,
		})
		expect(response.status).toBe(201)
		expect(saved).toHaveLength(1)
	})

	test('one address is held back after its share, and only for what was saved', async () => {
		const { send, clock } = setup(undefined, 2)
		expect((await send({ ...form, url: '' })).status).toBe(400)
		expect((await send(form)).status).toBe(201)
		expect((await send(form)).status).toBe(201)
		expect((await send(form)).status).toBe(429)
		expect((await send(form, { 'x-forwarded-for': '203.0.113.1' })).status).toBe(201)
		clock.now += 3600
		expect((await send(form)).status).toBe(201)
	})

	test('says when it was not saved, and logs nothing of it', async () => {
		const full = await setup(async () => null).send(form)
		expect(full.status).toBe(429)
		const broken = await setup(async () => {
			throw new Error('Failing row contains (R-1, secret, https://bad.wisp.place/)')
		}).send(form)
		expect(broken.status).toBe(503)
		expect((await broken.json()).number).toBeUndefined()
		const logged = JSON.stringify(logs.map((log) => log.mock.calls))
		expect(logged).toContain('Could not save a report')
		for (const word of ['secret', 'bad.wisp.place', '198.51.100.7', 'scam']) expect(logged).not.toContain(word)
	})
})

test('the page asks for no more than the server takes', () => {
	for (const [field, limit] of Object.entries(REPORT_LIMITS))
		expect(PAGE).toMatch(new RegExp(`<(?:input|textarea) id="${field}" [^>]*maxlength="${limit}"`))
	expect(PAGE).not.toContain('type="file"')
})
