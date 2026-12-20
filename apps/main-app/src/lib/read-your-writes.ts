import { createHmac, timingSafeEqual } from 'node:crypto'

/**
 * Read-your-writes for the dashboard API: reads go to the local replica, and a
 * browser that just wrote carries the primary's WAL position in a short-lived
 * signed cookie. Before a replica read for that browser, the replica must have
 * replayed up to that position; otherwise the request reads the primary.
 *
 * This module is the pure half: LSN arithmetic, the cookie format and the
 * bounded wait. It opens no connection; db.ts supplies the queries.
 */

/** A PostgreSQL WAL position (`pg_lsn`) as an unsigned 64-bit integer. */
export type Lsn = bigint

const LSN_TEXT = /^([0-9A-Fa-f]{1,8})\/([0-9A-Fa-f]{1,8})$/

/** Parses `pg_lsn` text such as `16/B374D848`; anything else is null. */
export const parseLsn = (text: string | null | undefined): Lsn | null => {
	const match = text ? LSN_TEXT.exec(text) : null
	if (!match) return null
	return (BigInt(`0x${match[1]}`) << 32n) | BigInt(`0x${match[2]}`)
}

/** The `pg_lsn` text form, for logs and for passing a position back to PostgreSQL. */
export const formatLsn = (lsn: Lsn): string =>
	`${(lsn >> 32n).toString(16).toUpperCase()}/${(lsn & 0xffffffffn).toString(16).toUpperCase()}`

/** How long a written position is worth waiting for. Replay is far ahead of this by the time it lapses. */
export const READ_YOUR_WRITES_MAX_AGE_MS = 30_000
/** Clock difference between edges a cookie issued on another one may show. */
const ISSUED_AT_SKEW_MS = 5_000
const COOKIE_VERSION = '1'
const timedOut = Symbol('timed out')
const MAX_LSN = (1n << 64n) - 1n

export interface ReadYourWritesCookieOptions {
	secret: string
	/** Production cookies are `__Secure-` and Secure; local http development cannot set those. */
	secure: boolean
	now?: () => number
}

export interface ReadYourWritesCookie {
	readonly name: string
	/** The newest valid, unexpired position this request carries, or null. */
	minLsn(cookieHeader: string | null | undefined): Lsn | null
	/** The cookie value for a position written now. */
	valueFor(lsn: Lsn): string
	/** Attributes for Elysia's cookie jar; scoped to the API the dashboard reads. */
	readonly attributes: {
		httpOnly: true
		secure: boolean
		sameSite: 'strict'
		path: '/api'
		maxAge: number
	}
}

/**
 * The cookie is `1.<lsn hex>.<issued at ms>.<hmac>`. Signing is not about
 * secrecy: a forged position can only make a browser's own reads stricter, but
 * an unsigned one would let any client pin every request it sends to the
 * primary for as long as it likes.
 */
export const createReadYourWritesCookie = ({
	secret,
	secure,
	now = Date.now,
}: ReadYourWritesCookieOptions): ReadYourWritesCookie => {
	const name = secure ? '__Secure-wisp-ryw' : 'wisp-ryw'
	const sign = (payload: string): Buffer =>
		createHmac('sha256', secret).update(`wisp-read-your-writes:${payload}`).digest().subarray(0, 16)

	const verify = (value: string): Lsn | null => {
		const parts = value.split('.')
		if (parts.length !== 4 || parts[0] !== COOKIE_VERSION) return null
		const [, lsnHex, issuedAtText, signature] = parts as [string, string, string, string]
		if (!/^[0-9a-f]{1,16}$/.test(lsnHex) || !/^[0-9]{1,15}$/.test(issuedAtText)) return null

		const expected = sign(`${COOKIE_VERSION}.${lsnHex}.${issuedAtText}`)
		const given = Buffer.from(signature, 'base64url')
		if (given.length !== expected.length || !timingSafeEqual(given, expected)) return null

		const age = now() - Number(issuedAtText)
		if (age > READ_YOUR_WRITES_MAX_AGE_MS || age < -ISSUED_AT_SKEW_MS) return null
		const lsn = BigInt(`0x${lsnHex}`)
		return lsn <= MAX_LSN ? lsn : null
	}

	return {
		name,
		minLsn(cookieHeader) {
			if (!cookieHeader) return null
			let newest: Lsn | null = null
			for (const part of cookieHeader.split(';')) {
				const eq = part.indexOf('=')
				if (eq === -1 || part.slice(0, eq).trim() !== name) continue
				const lsn = verify(part.slice(eq + 1).trim())
				if (lsn !== null && (newest === null || lsn > newest)) newest = lsn
			}
			return newest
		},
		valueFor(lsn) {
			const payload = `${COOKIE_VERSION}.${lsn.toString(16)}.${now()}`
			return `${payload}.${sign(payload).toString('base64url')}`
		},
		attributes: {
			httpOnly: true,
			secure,
			sameSite: 'strict',
			path: '/api',
			maxAge: READ_YOUR_WRITES_MAX_AGE_MS / 1000,
		},
	}
}

/** The cookie as main-app sets it: Secure, and `__Secure-`, exactly where the session cookie is. */
export const dashboardReadYourWritesCookie = (secret: string): ReadYourWritesCookie =>
	createReadYourWritesCookie({ secret, secure: process.env.NODE_ENV === 'production' })

const WRITE_METHODS = new Set(['POST', 'PUT', 'PATCH', 'DELETE'])

/** The parts of Elysia's after-handle context the capture reads and writes. */
export interface WriteCaptureContext {
	request: Request
	response?: unknown
	set: { status?: number | string }
	cookie: Record<string, { set(options: { value: string } & ReadYourWritesCookie['attributes']): unknown }>
}

export interface WritePositionCaptureOptions {
	cookie: ReadYourWritesCookie
	/** The primary's WAL position now; null when there is no replica to wait for. */
	currentWritePosition: () => Promise<Lsn | null>
	onError?: () => void
}

/**
 * An after-handle hook giving the browser the primary's position after any
 * successful API write, so its next reads see that write. It keys on the
 * method rather than tracking each query: one more primary round trip on a
 * write that touched nothing costs less than a missed write would. Reads that
 * write as a side effect (a token refresh) are not covered; a stale replica
 * answer for those falls back to the primary on its own.
 */
export const createWritePositionCapture =
	({ cookie, currentWritePosition, onError }: WritePositionCaptureOptions) =>
	async ({ request, response, set, cookie: jar }: WriteCaptureContext): Promise<void> => {
		if (!WRITE_METHODS.has(request.method.toUpperCase())) return
		if (!new URL(request.url).pathname.startsWith('/api/')) return
		const status = response instanceof Response ? response.status : set.status
		if (typeof status === 'number' && status >= 400) return

		let lsn: Lsn | null
		try {
			lsn = await currentWritePosition()
		} catch {
			// The write stands; the browser's next reads may lag it by the replay delay.
			onError?.()
			return
		}
		if (lsn === null) return
		jar[cookie.name]?.set({ value: cookie.valueFor(lsn), ...cookie.attributes })
	}

/**
 * Pauses between replay checks, in milliseconds; the first check is immediate.
 * They add up to 200 ms. From an edge 100 ms from the primary, one primary
 * round trip costs about that much, so waiting longer than this saves nothing.
 */
export const DEFAULT_REPLAY_POLL_DELAYS_MS = [10, 20, 30, 40, 50, 50] as const
/** The whole wait, checks included: a replica slow to answer must not hold the request either. */
export const DEFAULT_REPLAY_WAIT_BUDGET_MS = 250

export interface ReplayWaitOptions {
	/** Reads the replica's replayed position. Holds a pool connection only for that one query. */
	readReplayLsn: () => Promise<Lsn | null>
	pollDelaysMs?: readonly number[]
	budgetMs?: number
	/** Called once per failed check; the caller's circuit decides what that means. */
	onError?: () => void
	sleep?: (ms: number) => Promise<void>
	now?: () => number
}

export interface ReplayWait {
	/** True once the replica has replayed `target`; false when it has not within the budget, or a check failed. */
	reached(target: Lsn): Promise<boolean>
	/** Records a replayed position seen elsewhere (the health probe), so later waits can skip the query. */
	observe(lsn: Lsn | null): void
	/** The newest replayed position seen so far, or null before the first. */
	known(): Lsn | null
}

export const createReplayWait = ({
	readReplayLsn,
	pollDelaysMs = DEFAULT_REPLAY_POLL_DELAYS_MS,
	budgetMs = DEFAULT_REPLAY_WAIT_BUDGET_MS,
	onError,
	sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
	now = Date.now,
}: ReplayWaitOptions): ReplayWait => {
	let known: Lsn | null = null
	// One query answers every request waiting at the same moment.
	let inFlight: Promise<Lsn | null> | undefined

	const observe = (lsn: Lsn | null): void => {
		if (lsn !== null && (known === null || lsn > known)) known = lsn
	}

	const check = (): Promise<Lsn | null> => {
		inFlight ??= readReplayLsn().finally(() => {
			inFlight = undefined
		})
		return inFlight
	}

	/** The check's answer, or `timedOut` once `ms` pass; the check itself keeps running for other waiters. */
	const checkWithin = async (ms: number): Promise<Lsn | null | typeof timedOut> => {
		let timer: ReturnType<typeof setTimeout> | undefined
		try {
			return await Promise.race([
				check(),
				new Promise<typeof timedOut>((resolve) => {
					timer = setTimeout(() => resolve(timedOut), ms)
				}),
			])
		} finally {
			clearTimeout(timer)
		}
	}

	return {
		observe,
		known: () => known,
		async reached(target) {
			if (known !== null && known >= target) return true
			const deadline = now() + budgetMs
			for (let attempt = 0; attempt <= pollDelaysMs.length; attempt++) {
				if (attempt > 0) await sleep(pollDelaysMs[attempt - 1] ?? 0)
				const remaining = deadline - now()
				if (remaining <= 0) return false
				let replayed: Lsn | null | typeof timedOut
				try {
					replayed = await checkWithin(remaining)
				} catch {
					onError?.()
					return false
				}
				if (replayed === timedOut) return false
				observe(replayed)
				if (known !== null && known >= target) return true
			}
			return false
		},
	}
}
