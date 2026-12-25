import type { PlaceWispV2SiteAwaitRecord } from '@wispplace/lexicons/atcute'
import { SessionExpiredError } from '../accounts/types'
import { type AccountClients, ok } from '../api/clients'
import { errorName, errorStatus } from '../api/errors'

/** The manifest record a deploy wrote, exactly as the PDS answered: which version of which site to ask about. */
export interface WrittenManifest {
	did: AccountClients['did']
	uri: string
	cid: string
}

type Answer = PlaceWispV2SiteAwaitRecord.$output

/** How far wisp has got with putting one deploy live. Only `live` means it is served everywhere. */
export type Rollout =
	| { status: 'waiting' }
	| { status: 'processing'; filesCompleted?: number; filesTotal?: number }
	| { status: 'propagating'; edgesLeft?: number }
	| { status: 'live' | 'superseded' }
	| { status: 'rejected'; reason?: string }
	/** Nobody can say: wisp was still at it when we stopped asking, or it could not be asked. Not a failure. */
	| { status: 'unconfirmed'; why: 'timeout' | 'unavailable' | 'signIn' }

/** How long to follow, in milliseconds. */
export interface RolloutTiming {
	/** The whole of it, whatever wisp answers. */
	deadline: number
	/** One request. wisp holds one for up to 5 s, so this only ends a connection that has died. */
	request: number
	/** The least time between two requests, so quick answers do not turn into a busy loop. */
	pace: number
	/** The pause after a first failed request; it doubles with each one after that, up to `maxBackoff`. */
	backoff: number
	maxBackoff: number
}

export const ROLLOUT_TIMING: RolloutTiming = {
	deadline: 120_000,
	request: 15_000,
	pace: 1000,
	backoff: 1000,
	maxBackoff: 10_000,
}

export interface FollowRollout {
	clients: AccountClients
	manifest: WrittenManifest
	/** Ends it silently: nothing is reported once this has fired. */
	signal: AbortSignal
	/** Called with every answer, the last of which is always one {@link isSettled} holds for. */
	onChange: (rollout: Rollout) => void
	timing?: RolloutTiming
}

export const isSettled = ({ status }: Rollout): boolean =>
	status !== 'waiting' && status !== 'processing' && status !== 'propagating'

const toRollout = (answer: Answer): Rollout => {
	switch (answer.status) {
		case 'processing':
			return { status: 'processing', filesCompleted: answer.filesCompleted, filesTotal: answer.filesTotal }
		case 'propagating':
			return { status: 'propagating', edgesLeft: answer.pendingEdges?.length }
		case 'rejected':
			return { status: 'rejected', reason: answer.reason }
		case 'live':
			return { status: 'live' }
		case 'superseded':
			return { status: 'superseded' }
		default:
			return { status: 'waiting' }
	}
}

/** Failures that pass: the network, and a server that is busy or down. A refusal stays one however often it is asked. */
const isPassing = (error: unknown): boolean => {
	const name = errorName(error)
	if (name === 'Overloaded' || name === 'Unavailable') return true
	const status = errorStatus(error)
	if (status === null) return error instanceof TypeError || error instanceof RequestTimeout
	return status === 408 || status === 429 || (status >= 500 && status !== 501)
}

/** The sign-in ended, or dates from before wisp's permissions covered this question. */
const needsSignIn = (error: unknown): boolean =>
	error instanceof SessionExpiredError || errorStatus(error) === 401 || errorStatus(error) === 403

class RequestTimeout extends Error {}

const sleep = (ms: number, signal: AbortSignal) =>
	new Promise<void>((resolve) => {
		if (signal.aborted) return resolve()
		const finish = () => {
			clearTimeout(timer)
			signal.removeEventListener('abort', finish)
			resolve()
		}
		const timer = setTimeout(finish, ms)
		signal.addEventListener('abort', finish)
	})

/** Runs a request for at most `ms`, and no longer than `signal` allows, even if the request ignores being aborted. */
async function within<T>(ms: number, signal: AbortSignal, request: (signal: AbortSignal) => Promise<T>): Promise<T> {
	const controller = new AbortController()
	const ended = sleep(ms, AbortSignal.any([signal, controller.signal])).then(() => {
		throw new RequestTimeout()
	})
	try {
		return await Promise.race([request(controller.signal), ended])
	} finally {
		controller.abort()
	}
}

/**
 * Follows a deploy that is already on the PDS until wisp serves it from every edge, says it never
 * will, or two minutes have passed. It never throws: not knowing is an answer too, because the
 * deploy itself stands whatever happens here. This is about what visitors are served; whether the
 * site list shows the deploy yet is site-sync's business.
 */
export async function followRollout(request: FollowRollout): Promise<void> {
	const { clients, manifest, signal, onChange, timing = ROLLOUT_TIMING } = request
	const until = performance.now() + timing.deadline
	const left = () => until - performance.now()
	const report = (rollout: Rollout) => {
		if (!signal.aborted) onChange(rollout)
	}
	const params = {
		uri: manifest.uri as PlaceWispV2SiteAwaitRecord.$params['uri'],
		cid: manifest.cid,
	}
	let after: number | undefined
	let failures = 0

	while (!signal.aborted && left() > 0) {
		const askedAt = performance.now()
		try {
			const answer = await within(Math.min(timing.request, left()), signal, (signal) =>
				ok(clients.wisp.get('place.wisp.v2.site.awaitRecord', { params: { ...params, after }, signal })),
			)
			// An answer about another version says nothing about this one.
			if (answer.uri !== manifest.uri || answer.cid !== manifest.cid) {
				return report({ status: 'unconfirmed', why: 'unavailable' })
			}
			const rollout = toRollout(answer)
			report(rollout)
			if (isSettled(rollout)) return
			after = answer.revision
			failures = 0
		} catch (error) {
			if (!isPassing(error)) {
				return report({ status: 'unconfirmed', why: needsSignIn(error) ? 'signIn' : 'unavailable' })
			}
			const pause = Math.min(timing.backoff * 2 ** failures, timing.maxBackoff)
			failures += 1
			await sleep(Math.min(pause, left()), signal)
			continue
		}
		await sleep(Math.min(askedAt + timing.pace - performance.now(), left()), signal)
	}
	// Still failing at the end means wisp could not be asked; otherwise it was simply not done yet.
	report({ status: 'unconfirmed', why: failures > 0 ? 'unavailable' : 'timeout' })
}
