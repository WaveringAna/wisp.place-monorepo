import { loadGzip } from './index'

/**
 * Compresses off the main thread: level 9 on a few megabytes takes long enough to freeze the page.
 * One job in, one answer out, matched by id (see worker-client.ts).
 */
interface Job {
	id: number
	bytes: Uint8Array
}

// The dashboard is type-checked as a page, so the worker's own scope is spelled out here.
const scope = self as unknown as {
	onmessage: ((event: MessageEvent<Job>) => void) | null
	postMessage(message: unknown, transfer: Transferable[]): void
}

scope.onmessage = async ({ data: { id, bytes } }) => {
	try {
		const gzipped = (await loadGzip())(bytes)
		scope.postMessage({ id, bytes: gzipped }, [gzipped.buffer])
	} catch (error) {
		scope.postMessage({ id, error: error instanceof Error ? error.message : 'could not compress the file' }, [])
	}
}
