import { createHash, timingSafeEqual } from 'node:crypto'
import type { Keypair } from '@atproto/crypto'
import { encode } from '@atproto/lex-cbor'
import type { Server, ServerWebSocket } from 'bun'
import { formatLabel, isCid, isHoldSubject, isLabelSubject, type LabelInput, signLabel } from './labels'
import { CSAM, isPrivateReason, isPublicReason, type Reason } from './reasons'
import type { Because, LabelStore, StoredLabel } from './store'

export type LabelerDeps = {
	did: string
	keypair: Keypair
	store: LabelStore
	/** Label values this labeler may emit; anything else is refused. */
	values: readonly string[]
	adminToken: string
	now?: () => Date
}

export type EmitRequest = LabelInput & { note?: string }

/** What a moderator takes down, why, and what they wrote about it. */
export type TakedownRequest = { uri: string; reason: Reason; note: string; moderator: string }

/** `release` ends the hold instead of placing it. */
type HoldRequest = { subject?: unknown; note?: unknown; release?: unknown }

export class LabelRequestError extends Error {}

const TAKEDOWN = '!takedown'
const BACKFILL_PAGE = 500
/** Live labels held for a subscriber while its backfill is still being read. */
const MAX_PENDING = 10_000
const QUERY_LIMIT_MAX = 250

type Subscriber = {
	ws: ServerWebSocket<SocketData>
	/** Highest seq sent on this socket. */
	sent: number
	ready: boolean
	pending: StoredLabel[]
	closed: boolean
}

type SocketData = { cursor: number | undefined; subscriber?: Subscriber }

export function encodeFrame(header: Record<string, unknown>, body: Record<string, unknown>): Uint8Array {
	const head = encode(header as never)
	const payload = encode(body as never)
	const frame = new Uint8Array(head.length + payload.length)
	frame.set(head)
	frame.set(payload, head.length)
	return frame
}

const labelsFrame = (label: StoredLabel) => {
	const { seq, ...wire } = label
	return encodeFrame({ op: 1, t: '#labels' }, { seq, labels: [wire] })
}

const errorFrame = (error: string, message: string) => encodeFrame({ op: -1 }, { error, message })

/** The JSON form of a label: `sig` as `{ $bytes }`, the lexicon's encoding of bytes in JSON. */
export function labelToJson({ seq: _seq, sig, ...label }: StoredLabel) {
	return { ...label, sig: { $bytes: Buffer.from(sig).toString('base64') } }
}

function tokenMatches(header: string | null, token: string): boolean {
	if (!header?.startsWith('Bearer ')) return false
	const digest = (value: string) => createHash('sha256').update(value).digest()
	return timingSafeEqual(digest(header.slice(7)), digest(token))
}

const xrpcError = (status: number, error: string, message: string) => Response.json({ error, message }, { status })

// The read methods are public, and web clients such as pds.ls call them from other origins.
const CORS_HEADERS = {
	'access-control-allow-origin': '*',
	'access-control-allow-methods': 'GET, OPTIONS',
	'access-control-allow-headers': '*',
	'access-control-max-age': '86400',
}

function withCors(res: Response): Response {
	for (const [name, value] of Object.entries(CORS_HEADERS)) res.headers.set(name, value)
	return res
}

function parseCursor(value: string | null): number | undefined | null {
	if (value === null) return undefined
	return /^\d{1,15}$/.test(value) ? Number(value) : null
}

/**
 * An atproto labeler: signs labels into an append-only log, streams them over
 * `com.atproto.label.subscribeLabels` and answers `com.atproto.label.queryLabels`.
 * New labels come only through the bearer-authenticated `POST /admin/labels`, and holds, which
 * are never published, through `/admin/holds`.
 */
export function createLabeler(deps: LabelerDeps) {
	const now = deps.now ?? (() => new Date())
	const subscribers = new Set<Subscriber>()
	// One append at a time, so log order, seq order and broadcast order agree.
	let appendChain: Promise<unknown> = Promise.resolve()

	function deliver(sub: Subscriber, label: StoredLabel) {
		if (sub.closed || label.seq <= sub.sent) return
		// 0 means Bun dropped the message: close, and the consumer resumes from its cursor.
		if (sub.ws.send(labelsFrame(label)) === 0) {
			sub.ws.close(1011, 'consumer too slow')
			return
		}
		sub.sent = label.seq
	}

	function broadcast(label: StoredLabel) {
		for (const sub of subscribers) {
			if (sub.ready) deliver(sub, label)
			else if (sub.pending.push(label) > MAX_PENDING) sub.ws.close(1011, 'consumer too slow')
		}
	}

	function validate(request: EmitRequest): LabelInput {
		if (typeof request.uri !== 'string' || !isLabelSubject(request.uri))
			throw new LabelRequestError('uri must be a DID or an at:// record URI')
		if (typeof request.val !== 'string' || !deps.values.includes(request.val))
			throw new LabelRequestError(`val must be one of ${deps.values.join(', ')}`)
		if (request.cid !== undefined && (typeof request.cid !== 'string' || !isCid(request.cid)))
			throw new LabelRequestError('cid must be a CID string')
		if (request.cid !== undefined && !request.uri.startsWith('at://'))
			throw new LabelRequestError('cid only applies to a record URI')
		if (request.exp !== undefined) {
			const exp = new Date(request.exp)
			if (Number.isNaN(exp.getTime()) || exp.toISOString() !== request.exp || exp <= now())
				throw new LabelRequestError('exp must be a future ISO 8601 UTC datetime')
		}
		return {
			uri: request.uri,
			val: request.val,
			...(request.cid ? { cid: request.cid } : {}),
			...(request.neg === true ? { neg: true } : {}),
			...(request.exp ? { exp: request.exp } : {}),
		}
	}

	const noteOf = (note: unknown) => (typeof note === 'string' ? note.slice(0, 2000) : '')

	const sign = (input: LabelInput) => signLabel(formatLabel(deps.did, input, now().toISOString()), deps.keypair)

	function inTurn<T>(work: () => Promise<T>): Promise<T> {
		const run = appendChain.then(work)
		appendChain = run.catch(() => undefined)
		return run
	}

	// What is on hold stays dark: its takedown can neither be lifted nor replaced by one that runs out.
	async function refuseIfHeld(subject: string) {
		if (await deps.store.isHeld(subject)) throw new LabelRequestError('the takedown of this subject cannot be changed')
	}

	/** Sign, store and stream one label. */
	async function emit(request: EmitRequest): Promise<StoredLabel> {
		const input = validate(request)
		return inTurn(async () => {
			if (input.val === TAKEDOWN && (input.neg || input.exp)) await refuseIfHeld(input.uri)
			const stored = await deps.store.append(await sign(input), noteOf(request.note))
			broadcast(stored)
			return stored
		})
	}

	/**
	 * Keep everything we have of an account or a site, taken down and untouched, until it is
	 * released. The hold and the takedown are one transaction, so nothing can purge in between.
	 */
	async function hold(request: HoldRequest, because: Because | null = null) {
		const input = validate({ uri: request.subject as string, val: TAKEDOWN })
		if (!isHoldSubject(input.uri)) throw new LabelRequestError('subject must be a DID or a place.wisp.fs record URI')
		return inTurn(async () => {
			const { label, purges } = await deps.store.hold(await sign(input), noteOf(request.note), because)
			if (label) broadcast(label)
			return { subject: input.uri, held: true, purges }
		})
	}

	/**
	 * Take a subject down and record why: with a label beside the `!takedown` for a public reason,
	 * and in private for any other. Answers with the `!takedown`, or null when its reason is private.
	 */
	async function takeDown({ uri, reason, note, moderator }: TakedownRequest): Promise<StoredLabel | null> {
		if (!isPublicReason(reason) && !isPrivateReason(reason)) throw new LabelRequestError('say what kind it was')
		const because = isPrivateReason(reason) ? { reason, note: noteOf(note), moderator } : null
		// Material that has to be preserved: a plain takedown would let the firehose service purge it.
		if (reason === CSAM) {
			await hold({ subject: uri, note: `taken down by ${moderator}` }, because)
			return null
		}
		const inputs = [TAKEDOWN, ...(isPublicReason(reason) ? [reason] : [])].map((val) => validate({ uri, val }))
		return inTurn(async () => {
			const stored = await deps.store.takeDown(await Promise.all(inputs.map(sign)), noteOf(note), because)
			stored.forEach(broadcast)
			return because ? null : (stored[0] ?? null)
		})
	}

	/** Lift a takedown, and every reason given for it with it. */
	async function restore({ uri, note }: { uri: string; note: string }) {
		const takedown = validate({ uri, val: TAKEDOWN, neg: true })
		return inTurn(async () => {
			await refuseIfHeld(uri)
			const reasons = (await deps.store.current([uri], 0, QUERY_LIMIT_MAX))
				.filter((label) => isPublicReason(label.val) && !label.neg && (!label.exp || new Date(label.exp) > now()))
				.map(({ val, cid }): LabelInput => ({ uri, val, neg: true, ...(cid ? { cid } : {}) }))
			const signed = await Promise.all([takedown, ...reasons].map(sign))
			const restored = await deps.store.restore(signed, uri, noteOf(note))
			restored.labels.forEach(broadcast)
			return restored
		})
	}

	/** The takedown outlives its hold: lifting it is a label like any other. */
	async function release(request: HoldRequest) {
		const { subject } = request
		if (typeof subject !== 'string') throw new LabelRequestError('subject must be a string')
		if (!(await inTurn(() => deps.store.release(subject)))) throw new LabelRequestError('subject is not on hold')
		return { subject, held: false }
	}

	async function startSubscription(sub: Subscriber, cursor: number | undefined) {
		subscribers.add(sub)
		const head = await deps.store.latestSeq()
		if (cursor === undefined) {
			sub.sent = head
		} else if (cursor > head) {
			sub.ws.send(errorFrame('FutureCursor', 'Cursor is ahead of the latest label'))
			sub.ws.close(1008, 'FutureCursor')
			return
		} else {
			sub.sent = cursor
			while (!sub.closed) {
				const page = await deps.store.after(sub.sent, BACKFILL_PAGE)
				for (const label of page) deliver(sub, label)
				if (page.length < BACKFILL_PAGE) break
			}
		}
		sub.ready = true
		for (const label of sub.pending) deliver(sub, label)
		sub.pending = []
	}

	async function queryLabels(url: URL): Promise<Response> {
		const patterns = url.searchParams.getAll('uriPatterns')
		if (patterns.length === 0) return xrpcError(400, 'InvalidRequest', 'uriPatterns is required')
		const sources = url.searchParams.getAll('sources')
		const limitParam = url.searchParams.get('limit')
		const limit = limitParam === null ? 50 : Number(limitParam)
		if (!Number.isInteger(limit) || limit < 1 || limit > QUERY_LIMIT_MAX)
			return xrpcError(400, 'InvalidRequest', `limit must be 1-${QUERY_LIMIT_MAX}`)
		const cursor = parseCursor(url.searchParams.get('cursor'))
		if (cursor === null) return xrpcError(400, 'InvalidRequest', 'cursor must be a sequence number')
		if (sources.length > 0 && !sources.includes(deps.did)) return Response.json({ labels: [] })
		const labels = await deps.store.current(patterns, cursor ?? 0, limit)
		const last = labels[labels.length - 1]
		return Response.json({
			...(labels.length === limit && last ? { cursor: String(last.seq) } : {}),
			labels: labels.map(labelToJson),
		})
	}

	/** A write behind the admin token. */
	async function admin<T>(req: Request, write: (body: T) => Promise<unknown>): Promise<Response> {
		if (!tokenMatches(req.headers.get('authorization'), deps.adminToken))
			return xrpcError(401, 'AuthenticationRequired', 'Bearer token required')
		let body: unknown
		try {
			body = await req.json()
		} catch {
			return xrpcError(400, 'InvalidRequest', 'Body must be JSON')
		}
		try {
			return Response.json(await write((body ?? {}) as T))
		} catch (error) {
			if (error instanceof LabelRequestError) return xrpcError(400, 'InvalidRequest', error.message)
			throw error
		}
	}

	async function listHolds(req: Request): Promise<Response> {
		if (!tokenMatches(req.headers.get('authorization'), deps.adminToken))
			return xrpcError(401, 'AuthenticationRequired', 'Bearer token required')
		return Response.json({ holds: await deps.store.holds() }, { headers: { 'cache-control': 'no-store' } })
	}

	async function fetch(req: Request, server: Server<SocketData>): Promise<Response | undefined> {
		const url = new URL(req.url)
		if (!url.pathname.startsWith('/xrpc/') || url.pathname === '/xrpc/com.atproto.label.subscribeLabels')
			return route(req, url, server)
		if (req.method === 'OPTIONS') return withCors(new Response(null, { status: 204 }))
		const res = await route(req, url, server)
		return res && withCors(res)
	}

	async function route(req: Request, url: URL, server: Server<SocketData>): Promise<Response | undefined> {
		switch (url.pathname) {
			case '/xrpc/com.atproto.label.subscribeLabels': {
				const cursor = parseCursor(url.searchParams.get('cursor'))
				if (cursor === null) return xrpcError(400, 'InvalidRequest', 'cursor must be a sequence number')
				if (server.upgrade(req, { data: { cursor } })) return undefined
				return xrpcError(426, 'InvalidRequest', 'subscribeLabels is a WebSocket endpoint')
			}
			case '/xrpc/com.atproto.label.queryLabels':
				return req.method === 'GET' ? queryLabels(url) : xrpcError(405, 'InvalidRequest', 'Use GET')
			case '/admin/labels':
				return req.method === 'POST'
					? admin<EmitRequest>(req, async (body) => labelToJson(await emit(body)))
					: xrpcError(405, 'InvalidRequest', 'Use POST')
			case '/admin/holds':
				if (req.method === 'GET') return listHolds(req)
				return req.method === 'POST'
					? admin<HoldRequest>(req, (body) => (body.release === true ? release(body) : hold(body)))
					: xrpcError(405, 'InvalidRequest', 'Use GET or POST')
			case '/xrpc/_health':
				return Response.json({ version: 'wisp-labeler' })
			case '/':
				return new Response(`This is the wisp.place labeler (${deps.did}).\n`)
			default:
				return url.pathname.startsWith('/xrpc/')
					? xrpcError(501, 'MethodNotImplemented', 'Method not implemented')
					: new Response('Not found', { status: 404 })
		}
	}

	const websocket = {
		open(ws: ServerWebSocket<SocketData>) {
			const sub: Subscriber = { ws, sent: 0, ready: false, pending: [], closed: false }
			ws.data.subscriber = sub
			startSubscription(sub, ws.data.cursor).catch(() => {
				sub.closed = true
				ws.close(1011, 'internal error')
			})
		},
		message() {
			// subscribeLabels is server-to-client only.
		},
		close(ws: ServerWebSocket<SocketData>) {
			const sub = ws.data.subscriber
			if (!sub) return
			sub.closed = true
			subscribers.delete(sub)
		},
	}

	return { fetch, websocket, emit, takeDown, restore, hold, subscriberCount: () => subscribers.size }
}
