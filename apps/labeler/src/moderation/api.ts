import { createHash, timingSafeEqual } from 'node:crypto'
import { CSAM, isPrivateReason, isPublicReason } from '../reasons'
import { type createLabeler, LabelRequestError } from '../server'
import type { ModeratorAuth } from './auth'
import type { ReportStore } from './reports'
import type { ModerationStore } from './store'
import {
	type CloseReportRequest,
	type CybertipRequest,
	type HoldReportRequest,
	type LabelRequest,
	MODERATION_ACTIONS,
	type ModerationAction,
	OUTCOMES,
	type QueueView,
	type Report,
	type ReportState,
	type SiteSummary,
	VERDICTS,
	type Verdict,
	type VerdictRequest,
} from './types'

const DID = /^did:(plc:[a-z2-7]{24}|web:[a-zA-Z0-9.%-]+)$/
const SITE_URI = /^at:\/\/(did:(?:plc:[a-z2-7]{24}|web:[a-zA-Z0-9.%-]+))\/place\.wisp\.fs\/([a-zA-Z0-9._~:-]{1,512})$/
const VIEWS: readonly QueueView[] = ['flagged', 'pending', 'recent', 'reviewed']
const NOTE_MAX = 1000

/** The account a subject belongs to: the DID itself, or the DID inside a site URI. */
export function subjectDid(uri: string): string | null {
	if (DID.test(uri)) return uri
	return SITE_URI.exec(uri)?.[1] ?? null
}

const json = (body: unknown, status = 200) => Response.json(body, { status, headers: { 'cache-control': 'no-store' } })
const fail = (status: number, error: string) => json({ error }, status)

type Caller = { kind: 'moderator'; did: string } | { kind: 'token' }

export type LabelerActions = Pick<ReturnType<typeof createLabeler>, 'emit' | 'takeDown' | 'restore' | 'hold'>

export type ModerationApiDeps = {
	store: ModerationStore
	reports: ReportStore
	auth: Pick<ModeratorAuth, 'moderator' | 'handle'>
	/** What signs and publishes labels, and places holds. */
	labeler: LabelerActions
	/** Lets the daily briefing read and record verdicts. It can never label. */
	apiToken?: string
}

/**
 * The moderator API under /api. Every read is a single query against the
 * moderation tables; writes return what changed so the interface can merge it
 * without reloading.
 */
export function createModerationApi({ store, reports, auth, labeler, apiToken = '' }: ModerationApiDeps) {
	const digest = (v: string) => createHash('sha256').update(v).digest()
	const tokenDigest = apiToken.length >= 32 ? digest(apiToken) : null

	async function caller(req: Request): Promise<Caller | null> {
		const did = await auth.moderator(req)
		if (did) return { kind: 'moderator', did }
		const header = req.headers.get('authorization')
		if (tokenDigest && header?.startsWith('Bearer ') && timingSafeEqual(digest(header.slice(7)), tokenDigest))
			return { kind: 'token' }
		return null
	}

	/** Wraps a handler: who may call it, and writes only as JSON (which a cross-site form cannot send). */
	const route =
		(handler: (req: Request, who: Caller) => Promise<Response>, { token = true } = {}) =>
		async (req: Request): Promise<Response> => {
			const who = await caller(req)
			if (!who || (who.kind === 'token' && !token)) return fail(401, 'sign in required')
			if (req.method !== 'GET' && !req.headers.get('content-type')?.startsWith('application/json'))
				return fail(415, 'send JSON')
			return handler(req, who)
		}

	/** A route of a signed-in moderator only: what it shows or does is not for the token. */
	const moderatorRoute = (handler: (req: Request, moderator: string) => Promise<Response>) =>
		route(async (req, who) => (who.kind === 'moderator' ? handler(req, who.did) : fail(401, 'sign in required')), {
			token: false,
		})

	/** The sites as this caller may see them. The token is not told that anything is private. */
	const shownTo = async (who: Caller, sites: readonly SiteSummary[]) =>
		who.kind === 'moderator' ? store.confide(sites) : sites

	/** The answer for a write the labeler may refuse. */
	async function refusable(write: () => Promise<Response>): Promise<Response> {
		try {
			return await write()
		} catch (error) {
			if (error instanceof LabelRequestError) return fail(409, error.message)
			throw error
		}
	}

	/** Changes one report, and answers with it as it is then. */
	const reportRoute = <T extends { number: string }>(
		change: (input: T, report: Report, moderator: string) => Promise<Response | undefined>,
	) =>
		moderatorRoute(async (req, moderator) => {
			const input = await body<T>(req)
			const report = typeof input?.number === 'string' ? await reports.get(input.number) : null
			if (!input || !report) return fail(404, 'no such report')
			return await refusable(
				async () => (await change(input, report, moderator)) ?? json({ report: await reports.get(report.number) }),
			)
		})

	async function body<T>(req: Request): Promise<T | null> {
		try {
			return (await req.json()) as T
		} catch {
			return null
		}
	}

	return {
		'/api/me': {
			GET: route(
				async (_req, who) =>
					who.kind === 'moderator'
						? json({ did: who.did, handle: await auth.handle(who.did) })
						: fail(401, 'sign in required'),
				{ token: false },
			),
		},

		'/api/queue': {
			GET: route(async (req, who) => {
				const params = new URL(req.url).searchParams
				const view = (params.get('view') ?? 'flagged') as QueueView
				if (!VIEWS.includes(view)) return fail(400, `view must be one of ${VIEWS.join(', ')}`)
				const limit = Number(params.get('limit') ?? 30)
				if (!Number.isInteger(limit) || limit < 1 || limit > 100) return fail(400, 'limit must be 1-100')
				const [page, counts] = await Promise.all([store.queue(view, params.get('cursor'), limit), store.counts()])
				return json({ ...page, items: await shownTo(who, page.items), counts })
			}),
		},

		'/api/account/:did': {
			GET: route(async (req, who) => {
				const did = decodeURIComponent((req as Request & { params: { did: string } }).params.did)
				if (!DID.test(did)) return fail(400, 'not a DID')
				const account = await store.account(did)
				if (who.kind !== 'moderator') return json(account)
				const [sites, reasons] = await Promise.all([store.confide(account.sites), store.privateReasonsOn([did])])
				return json({ ...account, sites, labels: [...account.labels, ...reasons] })
			}),
		},

		'/api/search': {
			GET: route(async (req, who) => {
				const q = new URL(req.url).searchParams.get('q')?.trim().replace(/^@/, '') ?? ''
				if (q.length < 2 || q.length > 300) return fail(400, 'q must be 2-300 characters')
				return json({ items: await shownTo(who, await store.search(q)) })
			}),
		},

		'/api/events': {
			GET: route(async (req) => json(await store.events(new URL(req.url).searchParams.get('cursor'), 50))),
		},

		'/api/verdict': {
			POST: route(async (req, who) => {
				const input = await body<VerdictRequest>(req)
				if (!input || typeof input.uri !== 'string' || !subjectDid(input.uri))
					return fail(400, 'uri must be a site record URI or an account DID')
				if (input.verdict !== null && !VERDICTS.includes(input.verdict as Verdict))
					return fail(400, `verdict must be null or one of ${VERDICTS.join(', ')}`)
				const note = typeof input.note === 'string' ? input.note.slice(0, NOTE_MAX) : ''
				const actor = who.kind === 'moderator' ? who.did : 'token:briefing'
				await store.setVerdict(input.uri, input.verdict, note, actor)
				const site = input.uri.startsWith('at://') ? await store.site(input.uri) : null
				return json({ site: site && ((await shownTo(who, [site]))[0] ?? null) })
			}),
		},

		'/api/label': {
			POST: moderatorRoute(async (req, moderator) => {
				const input = await body<LabelRequest>(req)
				const did = input && typeof input.uri === 'string' ? subjectDid(input.uri) : null
				if (!input || !did) return fail(400, 'uri must be a site record URI or an account DID')
				const { uri, val, reason } = input
				if (!MODERATION_ACTIONS.includes(val as ModerationAction))
					return fail(400, `val must be one of ${MODERATION_ACTIONS.join(', ')}`)
				const note = typeof input.note === 'string' ? input.note.slice(0, NOTE_MAX) : ''
				const neg = input.neg === true
				const takesDown = val === '!takedown' && !neg
				if (takesDown && !isPublicReason(reason) && !isPrivateReason(reason))
					return fail(400, 'reason must say what kind it was')

				return await refusable(async () => {
					// What the log may say: nothing beyond the bare label where the reason is private,
					// because the token reads it too.
					let logged: Record<string, unknown> = { val, neg, note: '' }
					if (takesDown && reason) {
						const label = await labeler.takeDown({ uri, reason, note, moderator })
						if (label) logged = { val, neg, note, seq: label.seq, reason }
					} else if (val === '!takedown') {
						const restored = await labeler.restore({ uri, note })
						if (!restored.private) logged = { val, neg, note, seq: restored.labels[0]?.seq }
					} else {
						logged = { val, neg, note, seq: (await labeler.emit({ uri, val, neg, note })).seq }
					}
					await store.event(uri, 'label', moderator, logged)
					const subjects = uri === did ? [did] : [uri, did]
					const [labels, reasons] = await Promise.all([store.labelsOn(subjects), store.privateReasonsOn(subjects)])
					return json({ labels: [...labels, ...reasons] })
				})
			}),
		},

		'/api/reports': {
			GET: moderatorRoute(async (req) => {
				const params = new URL(req.url).searchParams
				const state = (params.get('state') ?? 'open') as ReportState
				if (state !== 'open' && state !== 'closed') return fail(400, 'state must be open or closed')
				return json(await reports.list(state, params.get('cursor'), 20))
			}),
		},

		'/api/reports/:number': {
			GET: moderatorRoute(async (req) => {
				const report = await reports.get((req as Request & { params: { number: string } }).params.number)
				return report ? json({ report }) : fail(404, 'no such report')
			}),
		},

		'/api/reports/:number/copies': {
			GET: moderatorRoute(async (req) => {
				const report = await reports.get((req as Request & { params: { number: string } }).params.number)
				if (!report) return fail(404, 'no such report')
				if (report.kind !== 'intimate') return fail(400, 'only an intimate picture is looked for elsewhere')
				return json(await reports.copies(report))
			}),
		},

		'/api/report/close': {
			POST: reportRoute<CloseReportRequest>(async (input, report, moderator) => {
				if (input.outcome === null) {
					await reports.reopen(report.number)
					return
				}
				if (!OUTCOMES.includes(input.outcome)) return fail(400, `outcome must be null or one of ${OUTCOMES.join(', ')}`)
				if (report.kind === 'child' && input.outcome === 'removed' && !report.cybertipId)
					return fail(409, 'this has to be reported to NCMEC first: save the number they give you, then close it')
				const note = typeof input.note === 'string' ? input.note.slice(0, NOTE_MAX) : ''
				await reports.close(report.number, input.outcome, note, moderator)
			}),
		},

		'/api/report/hold': {
			POST: reportRoute<HoldReportRequest>(async (input, report, moderator) => {
				const { subject } = input
				if (report.kind !== 'child') return fail(400, 'only a report about a child places a hold')
				if (!report.subjects.includes(subject)) return fail(400, 'the report does not name this site')
				const wasDown = (await store.labelsOn([subject])).some((label) => label.val === '!takedown')
				const because = { reason: CSAM, note: report.number, moderator }
				const { purges } = await labeler.hold({ subject, note: `report ${report.number}, by ${moderator}` }, because)
				if (!wasDown) await store.event(subject, 'label', moderator, { val: '!takedown', neg: false, note: '' })
				return json({ report: await reports.get(report.number), purges })
			}),
		},

		'/api/report/cybertip': {
			POST: reportRoute<CybertipRequest>(async (input, report) => {
				const id = typeof input.id === 'string' ? input.id.trim() : ''
				if (!/^[\w-]{0,64}$/.test(id)) return fail(400, 'that is not a CyberTipline report number')
				await reports.saveCybertip(report.number, id)
			}),
		},
	}
}
