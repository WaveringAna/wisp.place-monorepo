import type { DeployProgress } from '@wispplace/site-records'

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
	error: string | null
	/** The PDS refused a file for its size, which the person can only fix with whoever runs it. */
	pdsSizeLimit: boolean
}

export type UploadEvent =
	| { type: 'start'; title: string; status: string }
	| { type: 'progress'; progress: DeployProgress }
	| { type: 'done'; outcome: UploadOutcome }
	| { type: 'fail'; error: string; pdsSizeLimit: boolean }

export const RECENT_FILES = 8

export const idleUpload: UploadState = {
	title: null,
	status: '',
	running: false,
	recent: [],
	done: 0,
	outcome: null,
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
			return { ...state, running: false, outcome: event.outcome }
		case 'fail':
			return { ...state, running: false, error: event.error, pdsSizeLimit: event.pdsSizeLimit }
	}
}
