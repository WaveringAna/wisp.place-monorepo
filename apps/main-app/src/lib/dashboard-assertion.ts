/**
 * The dashboard client's client assertion backend (bluesky proposal 0010).
 *
 * The browser dashboard keeps its OAuth session, DPoP key included, in the browser and talks to
 * the user's PDS itself. A public client may only be refreshed for about two weeks, so the
 * dashboard registers as a confidential client instead, and this module signs the short client
 * assertion it sends with every PAR and token request. main-app never sees a token.
 *
 * The browser proves it holds the session's DPoP key with a proof signed by that key. The PDS
 * does not check an assertion's `cnf.jkt` against the DPoP key it is used with, so what ties an
 * assertion to one browser is this module alone: each session key is recorded with the browser's
 * device cookie the first time it asks, and is only ever signed for again from that browser.
 *
 * A PDS refuses a refresh whose assertion is signed with a different key than the session began
 * with, and deletes the grant. Each session key is therefore pinned to the kid it first got, and
 * keeps being signed with that key after a rotation for as long as the key is published.
 *
 * Pure: the keys, the store, the clock and randomness are what it is made from.
 */

export type DashboardAssertionErrorCode =
	| 'invalid_dpop_proof'
	| 'invalid_request'
	| 'origin_not_allowed'
	| 'device_mismatch'
	| 'key_retired'
	| 'rate_limited'

const STATUS: Record<DashboardAssertionErrorCode, number> = {
	invalid_dpop_proof: 400,
	invalid_request: 400,
	origin_not_allowed: 403,
	device_mismatch: 403,
	key_retired: 409,
	rate_limited: 429,
}

export type DashboardAssertionOutcome =
	/** `deviceCookie` is set again on every success, so its expiry slides while the browser keeps refreshing. */
	| { status: 200; body: { assertion: string }; deviceCookie: string }
	| { status: number; body: { error: DashboardAssertionErrorCode; message: string } }

/** One of our signing keys: ES256, signing a JWT with `kid` in its header. */
export interface AssertionKey {
	kid: string
	sign(payload: Record<string, unknown>): Promise<string>
}

/** The keyset in signing order: the first key is the one new sessions start with. */
export type AssertionKeyset = () => Promise<readonly AssertionKey[]>

/** One browser session key, as recorded. Times are unix seconds. */
export interface SessionKeyRow {
	jkt: string
	deviceHash: string
	kid: string
	createdAt: number
	lastUsedAt: number
}

export interface SessionKeyStore {
	find(jkt: string): Promise<SessionKeyRow | null>
	/**
	 * Records a new session key, then drops that device's least recently used keys beyond
	 * `maxPerDevice`. False when the key was recorded meanwhile (by a parallel first request).
	 */
	insert(row: SessionKeyRow, maxPerDevice: number): Promise<boolean>
	/** Marks a key used at `now`, never at its own creation second, so one use reads as one. */
	touch(jkt: string, now: number): Promise<void>
	remove(jkt: string): Promise<void>
}

export interface DashboardAssertionRequest {
	/** The request's Origin header. */
	origin: string | null
	/** The DPoP header. */
	dpop: string | null
	/** The raw request body. */
	body: string
	/** The device cookie the browser sent, if any. */
	deviceCookie: string | null
	/** A stable key for the client's address, for rate limiting new session keys. */
	clientAddress: string
}

export interface DashboardAssertionLimits {
	/** New session keys one address may record per window. */
	newKeysPerAddress: number
	/** New session keys one device may record per window. */
	newKeysPerDevice: number
	/**
	 * New session keys this instance records per window, whoever asks. The two limits above key
	 * on a forwarded address and a cookie the client picks, so a client rotating both evades them;
	 * this one bounds the table's growth by something we control. Known keys are never limited,
	 * so existing sessions keep refreshing while it is tripped.
	 */
	newKeysPerInstance: number
	windowSeconds: number
	/** Session keys kept per device; the least recently used beyond this are dropped. */
	keysPerDevice: number
}

export const DEFAULT_DASHBOARD_ASSERTION_LIMITS: DashboardAssertionLimits = {
	// Generous for a household or office behind one address, where every sign-in is one key.
	newKeysPerAddress: 60,
	newKeysPerDevice: 20,
	// wisp's real sign-in rate is orders of magnitude below this.
	newKeysPerInstance: 3000,
	windowSeconds: 60 * 60,
	// Every sign-in, of every account, makes a key; months of them still fit.
	keysPerDevice: 50,
}

export interface DashboardAssertionDeps {
	/** The dashboard's client_id: what `iss` and `sub` must be. */
	clientId: string
	/** The endpoint's absolute URL; a proof's `htu` must be exactly this. */
	endpoint: string
	/** The only Origin allowed to ask. */
	origin: string
	keys: AssertionKeyset
	store: SessionKeyStore
	/** Unix seconds. */
	now?: () => number
	randomBytes?: (length: number) => Uint8Array
	/** Accept `http://localhost` and `http://127.0.0.1` authorization servers (devnets only). */
	allowLoopbackAudience?: boolean
	limits?: DashboardAssertionLimits
	/** Told once per window when the per-instance limit trips; never given client data. */
	warn?: (message: string) => void
}

/** A proof older or newer than this is refused; it also bounds how long a proof's jti is remembered. */
export const PROOF_WINDOW_S = 60
/** A PDS accepts an assertion up to 60 s after its iat. */
export const ASSERTION_LIFETIME_S = 60
/** A key's last use is written at most this often. */
const TOUCH_INTERVAL_S = 60 * 60
/** The body is `{"aud":"<origin>"}`; anything much longer is not one. */
export const MAX_ASSERTION_BODY_BYTES = 4096
const DEVICE_COOKIE_PATTERN = /^[A-Za-z0-9_-]{43}$/

class Refusal extends Error {
	constructor(
		readonly code: DashboardAssertionErrorCode,
		message: string,
	) {
		super(message)
	}
}

const refuse = (code: DashboardAssertionErrorCode, message: string): never => {
	throw new Refusal(code, message)
}

const encoder = new TextEncoder()
const base64url = (bytes: Uint8Array | ArrayBuffer): string =>
	Buffer.from(bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes)).toString('base64url')

const decodeSegment = (segment: string): unknown => {
	try {
		return JSON.parse(Buffer.from(segment, 'base64url').toString('utf8'))
	} catch {
		return refuse('invalid_dpop_proof', 'The DPoP proof is not a readable JWT.')
	}
}

const isObject = (value: unknown): value is Record<string, unknown> =>
	typeof value === 'object' && value !== null && !Array.isArray(value)

/** RFC 7638 thumbprint of a P-256 public key: its required members, in order, hashed. */
export const jwkThumbprint = async (jwk: { crv: string; kty: string; x: string; y: string }): Promise<string> => {
	const canonical = JSON.stringify({ crv: jwk.crv, kty: jwk.kty, x: jwk.x, y: jwk.y })
	return base64url(await crypto.subtle.digest('SHA-256', encoder.encode(canonical)))
}

const sha256Hex = (value: string): string => new Bun.CryptoHasher('sha256').update(value).digest('hex')

/**
 * jti values of proofs seen within the proof window, per instance. Keeping it in memory is
 * enough: a proof replayed to another instance only yields one more assertion bound to the same
 * key, and the device check still has to pass for it.
 */
class SeenProofs {
	readonly #until = new Map<string, number>()
	constructor(readonly max = 100_000) {}

	/** False when `jti` was already seen and is still within its window. */
	remember(jti: string, until: number, now: number): boolean {
		const seen = this.#until.get(jti)
		if (seen !== undefined && seen >= now) return false
		if (this.#until.size >= this.max) {
			for (const [key, expiry] of this.#until) if (expiry < now) this.#until.delete(key)
			// Still full of live entries: the oldest go first. Insertion order is age order.
			for (const key of this.#until.keys()) {
				if (this.#until.size < this.max) break
				this.#until.delete(key)
			}
		}
		this.#until.set(jti, until)
		return true
	}
}

/** Fixed-window counters, per instance; enough to stop one client minting rows without end. */
class WindowCounter {
	readonly #windows = new Map<string, { start: number; count: number }>()
	constructor(
		readonly limit: number,
		readonly windowSeconds: number,
		readonly maxKeys = 50_000,
	) {}

	#window(key: string, now: number) {
		const current = this.#windows.get(key)
		return current && now - current.start < this.windowSeconds ? current : { start: now, count: 0 }
	}

	/** When the window `key` is counted in began. */
	windowStart(key: string, now: number): number {
		return this.#window(key, now).start
	}

	/** Whether `key` has room left in this window. */
	allows(key: string, now: number): boolean {
		return this.#window(key, now).count < this.limit
	}

	/** Counts one for `key`. */
	take(key: string, now: number): void {
		const window = this.#window(key, now)
		window.count++
		this.#windows.delete(key)
		if (this.#windows.size >= this.maxKeys) {
			const oldest = this.#windows.keys().next()
			if (!oldest.done) this.#windows.delete(oldest.value)
		}
		this.#windows.set(key, window)
	}
}

const isLoopbackHost = (hostname: string) =>
	hostname === 'localhost' || hostname === '127.0.0.1' || hostname === '[::1]'

export function createDashboardAssertions(deps: DashboardAssertionDeps) {
	const {
		clientId,
		endpoint,
		origin,
		keys,
		store,
		now = () => Math.floor(Date.now() / 1000),
		randomBytes = (length) => crypto.getRandomValues(new Uint8Array(length)),
		allowLoopbackAudience = false,
		limits = DEFAULT_DASHBOARD_ASSERTION_LIMITS,
		warn = () => {},
	} = deps
	const seenProofs = new SeenProofs()
	const perAddress = new WindowCounter(limits.newKeysPerAddress, limits.windowSeconds)
	const perDevice = new WindowCounter(limits.newKeysPerDevice, limits.windowSeconds)
	const perInstance = new WindowCounter(limits.newKeysPerInstance, limits.windowSeconds)
	const INSTANCE = 'instance'
	/** Start of the last window the per-instance limit tripped in, so it is reported once per window. */
	let trippedWindow: number | null = null

	/** Checks the proof the browser signed with its session key; returns that key's thumbprint. */
	const verifyProof = async (proof: string, at: number): Promise<string> => {
		const parts = proof.split('.')
		if (parts.length !== 3) refuse('invalid_dpop_proof', 'The DPoP proof is not a JWT.')
		const [headerSegment, payloadSegment, signatureSegment] = parts as [string, string, string]
		const header = decodeSegment(headerSegment)
		const payload = decodeSegment(payloadSegment)
		if (!isObject(header) || !isObject(payload)) return refuse('invalid_dpop_proof', 'The DPoP proof is not a JWT.')

		if (header.typ !== 'dpop+jwt') refuse('invalid_dpop_proof', 'The DPoP proof must have typ dpop+jwt.')
		if (header.alg !== 'ES256') refuse('invalid_dpop_proof', 'The DPoP proof must be signed with ES256.')
		const jwk = header.jwk
		if (
			!isObject(jwk) ||
			jwk.kty !== 'EC' ||
			jwk.crv !== 'P-256' ||
			typeof jwk.x !== 'string' ||
			typeof jwk.y !== 'string' ||
			'd' in jwk
		) {
			return refuse('invalid_dpop_proof', 'The DPoP proof must carry a public P-256 key.')
		}
		const publicJwk = { kty: 'EC', crv: 'P-256', x: jwk.x, y: jwk.y }

		let valid = false
		try {
			const key = await crypto.subtle.importKey('jwk', publicJwk, { name: 'ECDSA', namedCurve: 'P-256' }, false, [
				'verify',
			])
			valid = await crypto.subtle.verify(
				{ name: 'ECDSA', hash: 'SHA-256' },
				key,
				Buffer.from(signatureSegment, 'base64url'),
				encoder.encode(`${headerSegment}.${payloadSegment}`),
			)
		} catch {
			valid = false
		}
		if (!valid) refuse('invalid_dpop_proof', 'The DPoP proof signature does not verify.')

		if (payload.htm !== 'POST') refuse('invalid_dpop_proof', 'The DPoP proof must be for a POST.')
		if (payload.htu !== endpoint) refuse('invalid_dpop_proof', `The DPoP proof must be for ${endpoint}.`)
		if (typeof payload.iat !== 'number' || Math.abs(at - payload.iat) > PROOF_WINDOW_S) {
			refuse('invalid_dpop_proof', 'The DPoP proof is too old or from the future.')
		}
		if (typeof payload.jti !== 'string' || payload.jti.length < 8 || payload.jti.length > 256) {
			refuse('invalid_dpop_proof', 'The DPoP proof needs a jti.')
		}
		if (payload.ath !== undefined) refuse('invalid_dpop_proof', 'The DPoP proof must not name an access token.')
		if (!seenProofs.remember(payload.jti as string, (payload.iat as number) + PROOF_WINDOW_S, at)) {
			refuse('invalid_dpop_proof', 'The DPoP proof was already used.')
		}
		return await jwkThumbprint(publicJwk)
	}

	/** The authorization server the assertion is for: an https origin, nothing more. */
	const audienceOf = (body: string): string => {
		if (encoder.encode(body).byteLength > MAX_ASSERTION_BODY_BYTES)
			refuse('invalid_request', 'The request body is too large.')
		let parsed: unknown
		try {
			parsed = JSON.parse(body)
		} catch {
			return refuse('invalid_request', 'The request body must be JSON.')
		}
		const aud = isObject(parsed) ? parsed.aud : undefined
		if (typeof aud !== 'string') return refuse('invalid_request', 'The request body must name aud.')
		let url: URL
		try {
			url = new URL(aud)
		} catch {
			return refuse('invalid_request', 'aud must be the authorization server origin.')
		}
		const loopback = allowLoopbackAudience && url.protocol === 'http:' && isLoopbackHost(url.hostname)
		if ((url.protocol !== 'https:' && !loopback) || url.origin !== aud) {
			refuse('invalid_request', 'aud must be the https origin of the authorization server.')
		}
		return aud
	}

	const sign = async (key: AssertionKey, aud: string, jkt: string, at: number): Promise<string> =>
		await key.sign({
			iss: clientId,
			sub: clientId,
			aud,
			jti: base64url(randomBytes(18)),
			iat: at,
			exp: at + ASSERTION_LIFETIME_S,
			cnf: { jkt },
		})

	/** A session key seen before: only its own device may have it signed for, with its own key. */
	const signKnown = async (row: SessionKeyRow, presented: string | null, aud: string, at: number) => {
		if (presented === null || sha256Hex(presented) !== row.deviceHash) {
			return refuse('device_mismatch', 'This session was started in another browser; sign in again here.')
		}
		const deviceCookie = presented
		const key = (await keys()).find((candidate) => candidate.kid === row.kid)
		if (!key) {
			await store.remove(row.jkt)
			return refuse('key_retired', 'The key this session was signed with has been retired; sign in again.')
		}
		if (row.lastUsedAt === row.createdAt || at - row.lastUsedAt >= TOUCH_INTERVAL_S) await store.touch(row.jkt, at)
		return { status: 200 as const, body: { assertion: await sign(key, aud, row.jkt, at) }, deviceCookie }
	}

	const handle = async (request: DashboardAssertionRequest): Promise<DashboardAssertionOutcome> => {
		try {
			if (request.origin !== origin) refuse('origin_not_allowed', 'Only the wisp.place dashboard may ask for this.')
			if (!request.dpop) refuse('invalid_dpop_proof', 'A DPoP proof is required.')
			const at = now()
			const jkt = await verifyProof(request.dpop as string, at)
			const aud = audienceOf(request.body)

			const known = await store.find(jkt)
			if (known) return await signKnown(known, request.deviceCookie, aud, at)

			// A new session key: this browser's first request for it, normally its sign-in's PAR.
			const reuse = request.deviceCookie !== null && DEVICE_COOKIE_PATTERN.test(request.deviceCookie)
			const deviceCookie = reuse ? (request.deviceCookie as string) : base64url(randomBytes(32))
			const deviceHash = sha256Hex(deviceCookie)
			// A refused attempt counts against none of the limits.
			if (!perAddress.allows(request.clientAddress, at) || !perDevice.allows(deviceHash, at)) {
				refuse('rate_limited', 'Too many sign-ins from here; wait a while and try again.')
			}
			if (!perInstance.allows(INSTANCE, at)) {
				const window = perInstance.windowStart(INSTANCE, at)
				if (trippedWindow !== window) {
					trippedWindow = window
					warn(
						'[DashboardAssertion] New session key limit for this instance reached; refusing new sign-ins until the window ends',
					)
				}
				refuse('rate_limited', 'Too many sign-ins right now; wait a while and try again.')
			}
			perAddress.take(request.clientAddress, at)
			perDevice.take(deviceHash, at)
			perInstance.take(INSTANCE, at)
			const [signer] = await keys()
			if (!signer) throw new Error('no client assertion signing key is configured')
			const row = { jkt, deviceHash, kid: signer.kid, createdAt: at, lastUsedAt: at }
			if (!(await store.insert(row, limits.keysPerDevice))) {
				// A parallel first request recorded it; from here on it is a known key.
				const recorded = await store.find(jkt)
				if (!recorded) throw new Error('a session key was recorded and is already gone')
				return await signKnown(recorded, deviceCookie, aud, at)
			}
			const assertion = await sign(signer, aud, jkt, at)
			return { status: 200, body: { assertion }, deviceCookie }
		} catch (err) {
			if (err instanceof Refusal) return { status: STATUS[err.code], body: { error: err.code, message: err.message } }
			throw err
		}
	}

	return { handle }
}

export type DashboardAssertions = ReturnType<typeof createDashboardAssertions>
