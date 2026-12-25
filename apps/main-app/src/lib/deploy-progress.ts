/**
 * Progress of one published site version, for place.wisp.v2.site.awaitRecord.
 *
 * The firehose worker writes a short-lived Redis record per manifest CID, and
 * each edge acknowledges the invalidation it applied under that record's token.
 * The reader here combines the two; the waiter in front of it turns "tell me
 * when this changes" into bounded polling that callers of one version share.
 */

import { setTimeout as delay } from 'node:timers/promises'
import { createLogger } from '@wispplace/observability'
import { createTtlMemoryStore } from './ttl-memory-store'

const logger = createLogger('main-app:deploy-progress')

const MAX_EDGES = 32
/** Leaves room below each stored revision for one step per edge that acknowledged it. */
const REVISION_STEPS = 64
const EDGE_ID = /^[a-z0-9][a-z0-9_-]{0,31}$/
const TOKEN = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/
const REASON = /^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$/

export interface DeployTarget {
	did: string
	rkey: string
	cid: string
}

export interface DeploySnapshot {
	status: 'waiting' | 'processing' | 'propagating' | 'live' | 'rejected' | 'superseded'
	revision: number
	filesCompleted?: number
	filesTotal?: number
	pendingEdges?: string[]
	reason?: string
}

export class DeployProgressError extends Error {
	override name = 'DeployProgressError'

	constructor(
		readonly kind: 'overloaded' | 'unavailable',
		message: string,
	) {
		super(message)
	}
}

const unavailable = () => new DeployProgressError('unavailable', 'deploy progress is unavailable right now')

/**
 * The edges that must apply an update before it is live, from WISP_DEPLOY_EDGES.
 * Empty when unset or invalid: a partial list could call a deploy live too early.
 */
export function resolveDeployEdges(value: string | undefined): string[] {
	const edges = [
		...new Set(
			(value ?? '')
				.split(',')
				.map((edge) => edge.trim())
				.filter(Boolean),
		),
	]
	if (edges.length <= MAX_EDGES && edges.every((edge) => EDGE_ID.test(edge))) return edges
	logger.error('[DeployProgress] WISP_DEPLOY_EDGES is invalid; deploy progress is unavailable')
	return []
}

const isCount = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0

/** Checks what the firehose worker stored. Callers only ever see a reason that is a plain code. */
function parseRecord(raw: unknown): DeploySnapshot & { token?: string } {
	const record = typeof raw === 'string' ? JSON.parse(raw) : null
	const status: unknown = record?.status
	const revision: unknown = record?.revision
	if (status !== 'processing' && status !== 'propagating' && status !== 'rejected' && status !== 'superseded') {
		throw new TypeError('Unknown deploy status')
	}
	if (!isCount(revision) || !Number.isSafeInteger((revision + 1) * REVISION_STEPS)) {
		throw new TypeError('Invalid deploy revision')
	}

	const filesCompleted: unknown = record.filesCompleted ?? undefined
	const filesTotal: unknown = record.filesTotal ?? undefined
	if (
		(filesCompleted !== undefined && !isCount(filesCompleted)) ||
		(filesTotal !== undefined && !isCount(filesTotal))
	) {
		throw new TypeError('Invalid deploy file counts')
	}

	const token: unknown = record.token
	const reason: unknown = record.reason
	return {
		status,
		revision: revision * REVISION_STEPS,
		filesCompleted,
		filesTotal,
		token: typeof token === 'string' && TOKEN.test(token) ? token : undefined,
		reason: typeof reason === 'string' && REASON.test(reason) ? reason : undefined,
	}
}

export interface DeployStateRedis {
	send(command: string, args: string[]): Promise<unknown>
}

export interface DeployStateReaderDeps {
	connectRedis: () => Promise<DeployStateRedis | null>
	/** Whether the primary database holds exactly this version, fully stored. */
	isSiteRecordCurrent: (did: string, rkey: string, cid: string) => Promise<boolean>
	/** The cache invalidation stream the worker and the edges share; it prefixes their keys. */
	stream: string
	edges: readonly string[]
}

export type DeployStateReader = (target: DeployTarget) => Promise<DeploySnapshot>

export const createDeployStateReader =
	({ connectRedis, isSiteRecordCurrent, stream, edges }: DeployStateReaderDeps): DeployStateReader =>
	async ({ did, rkey, cid }) => {
		const redis = edges.length > 0 ? await connectRedis() : null
		if (!redis) throw unavailable()

		const raw = await redis.send('GET', [`${stream}:deploy:v1:record:${did}/${rkey}/${cid}`])
		if (raw === null) return { status: 'waiting', revision: 0 }
		const { token, ...snapshot } = parseRecord(raw)
		if (snapshot.status !== 'propagating') return snapshot
		if (!token) throw new TypeError('Missing deploy token')

		const members = await redis.send('SMEMBERS', [`${stream}:deploy:v1:ack:${token}`])
		if (!Array.isArray(members) && !(members instanceof Set)) throw new TypeError('Unexpected deploy acknowledgements')
		const acknowledged = new Set<unknown>(members)
		const pendingEdges = edges.filter((edge) => !acknowledged.has(edge))

		// Every edge can have applied a version that a newer one has replaced since.
		// The worker says when that happened; until it does, this is only not live.
		const live = pendingEdges.length === 0 && (await isSiteRecordCurrent(did, rkey, cid))
		return {
			...snapshot,
			status: live ? 'live' : 'propagating',
			revision: snapshot.revision + edges.length - pendingEdges.length,
			pendingEdges,
		}
	}

const DEFAULT_LIMITS = {
	/** How long a call that names a revision waits for the next one. */
	waitMs: 5_000,
	/** One version is read at most once per interval, however many callers wait on it. */
	pollIntervalMs: 500,
	readTimeoutMs: 1_000,
	/** Versions being read or waited on at once, in this process. */
	maxTargets: 256,
	/** Calls in flight at once, in this process and for one account. */
	maxCalls: 512,
	maxCallsPerAccount: 8,
	/** Calls one account may start per minute, in this process. */
	maxCallsPerMinute: 600,
}

export type DeployProgressLimits = typeof DEFAULT_LIMITS

export interface DeployProgress {
	/**
	 * The version's progress now or, given the revision the caller already has,
	 * as soon as it differs; after a few seconds, whatever it is then. An aborted
	 * signal ends the wait early.
	 */
	read(target: DeployTarget, options?: { after?: number; signal?: AbortSignal }): Promise<DeploySnapshot>
}

/** One version's latest read, shared by every call about it. */
interface Watch {
	callers: number
	reading: boolean
	readAt: number
	snapshot?: Promise<DeploySnapshot>
}

/** The deploy is over, so there is nothing to wait for. */
const isFinal = ({ status }: DeploySnapshot) => status === 'live' || status === 'rejected' || status === 'superseded'

export function createDeployProgress(
	readState: DeployStateReader,
	overrides: Partial<DeployProgressLimits> = {},
): DeployProgress {
	const limits = { ...DEFAULT_LIMITS, ...overrides }
	const watches = new Map<string, Watch>()
	const callsByAccount = new Map<string, number>()
	const recentCalls = createTtlMemoryStore<string, { count: number }>({ ttlMs: 60_000, max: 10_000 })
	let calls = 0

	const admit = (did: string): void => {
		const recent = recentCalls.get(did) ?? { count: 0 }
		if (recent.count === 0) recentCalls.set(did, recent)
		const inFlight = callsByAccount.get(did) ?? 0
		if (calls >= limits.maxCalls || inFlight >= limits.maxCallsPerAccount || recent.count >= limits.maxCallsPerMinute) {
			throw new DeployProgressError('overloaded', 'too many deploy progress requests; try again in a moment')
		}
		recent.count += 1
		calls += 1
		callsByAccount.set(did, inFlight + 1)
	}

	const release = (did: string): void => {
		calls -= 1
		const inFlight = callsByAccount.get(did) ?? 0
		if (inFlight > 1) callsByAccount.set(did, inFlight - 1)
		else callsByAccount.delete(did)
	}

	const join = (key: string): Watch => {
		let watch = watches.get(key)
		if (!watch) {
			if (watches.size >= limits.maxTargets) {
				throw new DeployProgressError('overloaded', 'too many deploys are being followed; try again in a moment')
			}
			watch = { callers: 0, reading: false, readAt: 0 }
			watches.set(key, watch)
		}
		watch.callers += 1
		return watch
	}

	// A read that outlives its callers keeps its place, so a stalled Redis or
	// database never has more than maxTargets of these reads queued behind it.
	const forgetIfIdle = (key: string, watch: Watch): void => {
		if (watch.callers === 0 && !watch.reading) watches.delete(key)
	}

	const readShared = async (key: string, watch: Watch, target: DeployTarget): Promise<DeploySnapshot> => {
		if (!watch.snapshot || (!watch.reading && performance.now() - watch.readAt >= limits.pollIntervalMs)) {
			watch.reading = true
			watch.readAt = performance.now()
			const { promise: timedOut, reject } = Promise.withResolvers<never>()
			const timer = setTimeout(() => reject(unavailable()), limits.readTimeoutMs)
			const reading = readState(target)
				.catch((error) => {
					if (error instanceof DeployProgressError) throw error
					// Driver errors can carry a connection URL, so only the class is logged.
					logger.warn('[DeployProgress] Read failed', {
						errorName: error instanceof Error ? error.name : 'UnknownError',
					})
					throw unavailable()
				})
				.finally(() => {
					clearTimeout(timer)
					watch.reading = false
					forgetIfIdle(key, watch)
				})
			// Later callers reuse the timeout too. A wedged driver must not retain
			// another promise reaction for every retry.
			watch.snapshot = Promise.race([reading, timedOut])
		}
		return watch.snapshot
	}

	return {
		async read(target, { after, signal } = {}) {
			admit(target.did)
			try {
				const key = `${target.did}/${target.rkey}/${target.cid}`
				const watch = join(key)
				try {
					const deadline = performance.now() + limits.waitMs
					let snapshot = await readShared(key, watch, target)
					while (after !== undefined && snapshot.revision === after && !isFinal(snapshot)) {
						const remaining = deadline - performance.now()
						if (remaining <= 0) break
						const canRead = remaining >= limits.pollIntervalMs + limits.readTimeoutMs
						await delay(canRead ? limits.pollIntervalMs : remaining, undefined, { signal }).catch(() => {})
						if (signal?.aborted || !canRead) break
						snapshot = await readShared(key, watch, target)
					}
					return snapshot
				} finally {
					watch.callers -= 1
					forgetIfIdle(key, watch)
				}
			} finally {
				release(target.did)
			}
		},
	}
}
