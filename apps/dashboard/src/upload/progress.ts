import type { DeployProgress } from '@wispplace/site-records'
import type { Rollout, WrittenManifest } from '../engines/rollout'
import { plural } from '../format'

export type FileStatus = 'uploading' | 'uploaded' | 'reused'

/** What the log says once an upload has finished. */
export interface UploadOutcome {
	/** Files the site now holds. */
	fileCount: number
	uploadedCount: number
	reusedCount: number
	skipped: readonly { name: string; reason: string }[]
	skippedCount: number
	/** Where it can be opened, when there is somewhere to show. */
	destination: string | null
	/** Something that went wrong after the upload itself succeeded. */
	warning?: string
	/** The record a public deploy wrote, which wisp then has to put live. A private upload has none. */
	manifest?: WrittenManifest
}

export interface UploadState {
	/** The command line of the log; null before the first upload. */
	title: string | null
	status: string
	running: boolean
	/** The last few files touched, newest last: a tail, not the whole manifest. */
	recent: { name: string; status: FileStatus }[]
	/** Files finished so far, uploaded or unchanged. */
	done: number
	outcome: UploadOutcome | null
	/** How far wisp is with putting the finished deploy live; null when there is nothing to put live. */
	rollout: Rollout | null
	error: string | null
	/** The PDS refused a file for its size, which the person can only fix with whoever runs it. */
	pdsSizeLimit: boolean
}

export type UploadEvent =
	| { type: 'start'; title: string; status: string }
	| { type: 'progress'; progress: DeployProgress }
	| { type: 'done'; outcome: UploadOutcome }
	| { type: 'rollout'; manifest: WrittenManifest; rollout: Rollout }
	| { type: 'fail'; error: string; pdsSizeLimit: boolean }

export const RECENT_FILES = 8

export const idleUpload: UploadState = {
	title: null,
	status: '',
	running: false,
	recent: [],
	done: 0,
	outcome: null,
	rollout: null,
	error: null,
	pdsSizeLimit: false,
}

const PHASES: Record<Extract<DeployProgress, { type: 'phase' }>['phase'], string> = {
	loading: 'reading the site',
	uploading: 'uploading',
	fallback: 'uploading again',
	planning: 'writing the manifest',
	committing: 'writing the manifest',
	cleanup: 'finalizing',
}

const withFile = (recent: UploadState['recent'], name: string, status: FileStatus) =>
	[...recent.filter((file) => file.name !== name), { name, status }].slice(-RECENT_FILES)

export function uploadReducer(state: UploadState, event: UploadEvent): UploadState {
	switch (event.type) {
		case 'start':
			return { ...idleUpload, title: event.title, status: event.status, running: true }
		case 'progress': {
			const { progress } = event
			if (progress.type === 'phase') {
				// A second pass over the files starts its count again.
				return { ...state, status: PHASES[progress.phase], ...(progress.phase === 'fallback' ? { done: 0 } : {}) }
			}
			const status: FileStatus = progress.status === 'started' ? 'uploading' : progress.status
			const done = state.done + (status === 'uploading' ? 0 : 1)
			return {
				...state,
				done,
				status: `uploading ${done}/${progress.total}`,
				recent: withFile(state.recent, progress.label, status),
			}
		}
		case 'done':
			return {
				...state,
				running: false,
				outcome: event.outcome,
				rollout: event.outcome.manifest ? { status: 'waiting' } : null,
			}
		case 'rollout': {
			// News of a deploy the log has moved on from, perhaps another account's, is not about this one.
			const shown = state.outcome?.manifest
			if (shown?.uri !== event.manifest.uri || shown.cid !== event.manifest.cid) return state
			return { ...state, rollout: event.rollout }
		}
		case 'fail':
			return { ...state, running: false, error: event.error, pdsSizeLimit: event.pdsSizeLimit }
	}
}

/** Where a deploy has got to, as the log's last line. */
export function rolloutText(rollout: Rollout): string {
	switch (rollout.status) {
		case 'waiting':
			return 'waiting for wisp to pick it up…'
		case 'processing':
			return rollout.filesTotal
				? `wisp is fetching the files, ${rollout.filesCompleted ?? 0}/${rollout.filesTotal}…`
				: 'wisp is fetching the files…'
		case 'propagating':
			return rollout.edgesLeft
				? `going live, ${plural(rollout.edgesLeft, 'server')} to go…`
				: 'going live on every server…'
		case 'live':
			return 'live everywhere'
		case 'superseded':
			return 'a newer deploy of this site replaced this one'
		case 'rejected': {
			const reason = rollout.reason
				?.replaceAll(/([a-z])([A-Z])/g, '$1 $2')
				.replaceAll(/[_-]/g, ' ')
				.toLowerCase()
			return `wisp could not put it live${reason ? `: ${reason}` : ''}`
		}
		case 'unconfirmed':
			switch (rollout.why) {
				case 'timeout':
					return 'not confirmed live yet. it is saved on your pds, and wisp may still be working on it'
				case 'signIn':
					return 'saved on your pds. sign in again to see here when a deploy is live'
				case 'unavailable':
					return 'could not check whether it is live. it is saved on your pds'
			}
	}
}
