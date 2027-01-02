import { Elysia } from 'elysia'
import { readBoundedBody } from '../lib/bounded-body'
import { logger } from '../lib/logger'
import { MAX_REPORT_BODY_BYTES, parseReport, type Report, ReportRefusal, type SaveReport } from '../lib/reports'
import { WindowCounter } from '../lib/window-counter'

export interface ReportRouteDeps {
	page: () => Promise<string>
	save: SaveReport
	/** A keyed hash of the client's address. It counts in memory here and goes nowhere else. */
	clientAddress: (request: Request) => string
	/** Reports one address may send in an hour. */
	perAddress?: number
	now?: () => number
}

const DEFAULT_PER_ADDRESS = 10
const WINDOW_SECONDS = 60 * 60

/**
 * The report form at /report, and what it sends. Reports only ever go in: nothing here reads one
 * back. What a person wrote, their address and the kind of report stay out of the logs, database
 * errors included, since those can quote the row.
 */
export const createReportRoutes = ({
	page,
	save,
	clientAddress,
	perAddress = DEFAULT_PER_ADDRESS,
	now = () => Math.floor(Date.now() / 1000),
}: ReportRouteDeps) => {
	const sent = new WindowCounter(perAddress, WINDOW_SECONDS)
	const answer = (status: number, body: Record<string, unknown>) =>
		Response.json(body, { status, headers: { 'Cache-Control': 'no-store' } })

	return new Elysia()
		.get('/report', async ({ set }) => {
			set.headers['Content-Type'] = 'text/html; charset=utf-8'
			return await page()
		})
		.post(
			'/report',
			async ({ request }) => {
				if (!request.headers.get('content-type')?.startsWith('application/json'))
					return answer(415, { message: 'This form needs JavaScript. Please write to contact@wisp.place instead.' })
				const body = await readBoundedBody(request, MAX_REPORT_BODY_BYTES)
				if (body === null) return answer(413, { message: 'That’s more than we can take.' })

				let report: Report
				try {
					report = parseReport(JSON.parse(body))
				} catch (error) {
					if (error instanceof ReportRefusal) return answer(400, { field: error.field, message: error.message })
					return answer(400, { message: 'We couldn’t read that.' })
				}

				const address = clientAddress(request)
				if (!sent.allows(address, now())) return answer(429, { message: 'That’s a lot of reports at once.' })
				let number: string | null
				try {
					number = await save(report)
				} catch (error) {
					logger.error(`[Report] Could not save a report: ${error instanceof Error ? error.name : 'unknown'}`)
					return answer(503, { message: 'We couldn’t save it.' })
				}
				if (number === null) {
					logger.warn('[Report] Refused a report: too many lately')
					return answer(429, { message: 'We’re getting too many reports right now.' })
				}
				sent.take(address, now())
				return answer(201, { number })
			},
			{ parse: 'none' },
		)
}
