import type { PlaceWispV2PrivateSiteCreate } from '@wispplace/lexicons/atcute'
import {
	createEmptySite,
	type DeployProgress,
	deploySite,
	type InvalidRule,
	prepareSiteFiles,
	type SiteCodec,
	SiteRecordsError,
	type SkippedFile,
	selectSiteFiles,
} from '@wispplace/site-records'
import { type AccountClients, ok, postForm } from '../api/clients'
import { errorStatus, errorText } from '../api/errors'
import { siteRepoFor } from '../api/site-repo'
import type { UploadLimits } from '../data/account'
import { formatLimit } from '../format'
import { rootedUploadPaths } from '../upload/paths'

/** Files read, compressed and uploaded at once: enough to keep a small PDS busy without tripping its rate limit. */
const UPLOAD_CONCURRENCY = 3

/** A picked or dropped file under the path it takes in the site: the chosen folder itself is not part of it. */
const withSitePaths = (files: readonly File[]) => {
	const paths = rootedUploadPaths(files)
	return files.map((file, index) => ({
		name: paths[index] ?? file.name,
		size: file.size,
		type: file.type,
		arrayBuffer: () => file.arrayBuffer(),
		text: () => file.text(),
	}))
}

const totalBytes = (files: readonly { size: number }[]) => files.reduce((sum, file) => sum + file.size, 0)

/**
 * Why these files cannot be uploaded, said before anything is sent; null when they can. The server
 * and the library enforce the same limits, this only says which one, and how far over.
 */
export function limitProblem(files: readonly File[], limits: UploadLimits, isPrivate: boolean): string | null {
	const maxFiles = isPrivate ? limits.privateSiteFileCount : limits.fileCount
	const maxBytes = isPrivate ? limits.privateSiteBytes : limits.siteBytes
	if (files.length > maxFiles) return `${files.length} files, and a site holds ${maxFiles} at most`
	const tooBig = isPrivate ? [] : files.filter((file) => file.size > limits.fileBytes)
	if (tooBig.length === 1) return `${tooBig[0]?.name} is over ${formatLimit(limits.fileBytes)}`
	if (tooBig.length > 1) return `${tooBig.length} files are over ${formatLimit(limits.fileBytes)} each`
	if (totalBytes(files) > maxBytes) return `over ${formatLimit(maxBytes)} in total`
	return null
}

export interface PublicDeploy {
	clients: AccountClients
	codec: SiteCodec
	siteName: string
	/** None creates the site with nothing in it. */
	files: readonly File[]
	limits: UploadLimits
	/** The subdomain a new site goes under, when it is not the account's default. */
	pin?: string
	signal?: AbortSignal
	onProgress?: (event: DeployProgress) => void
}

export interface PublicDeployResult {
	rkey: string
	/** The manifest record's address, as the PDS answered it. */
	uri: string
	/** The manifest record's CID, which is how the site list recognises this deploy. */
	cid: string
	fileCount: number
	uploadedCount: number
	reusedCount: number
	skipped: SkippedFile[]
	skippedCount: number
	/** The site deployed, but it could not be moved to the chosen subdomain: why. */
	pinFailure?: string
}

/** Deploys a public site from this browser: files go straight to the account's own PDS. */
export async function deployPublic(request: PublicDeploy): Promise<PublicDeployResult> {
	const { clients, codec, siteName, files, limits, pin, signal, onProgress } = request
	const repo = siteRepoFor(clients)
	const prepared = prepareSiteFiles(withSitePaths(files), {
		maxTotalBytes: limits.siteBytes,
		maxFileSize: limits.fileBytes,
		maxFileCount: limits.fileCount,
	})
	const { files: selected, skipped, skippedCount } = await selectSiteFiles(prepared)
	const written =
		files.length === 0
			? { ...(await createEmptySite({ repo, siteName, signal })), fileCount: 0, uploadedCount: 0, reusedCount: 0 }
			: await deploySite({
					repo,
					codec,
					siteName,
					files: selected,
					signal,
					onProgress,
					concurrency: UPLOAD_CONCURRENCY,
				})

	const result: PublicDeployResult = {
		rkey: siteName,
		uri: written.uri,
		cid: written.cid,
		fileCount: written.fileCount,
		uploadedCount: written.uploadedCount,
		reusedCount: written.reusedCount,
		skipped,
		skippedCount,
	}
	if (!pin) return result
	try {
		await ok(clients.wisp.post('place.wisp.v2.site.setAddress', { input: { siteRkey: siteName, domain: pin }, signal }))
		return result
	} catch (error) {
		return { ...result, pinFailure: errorText(error) }
	}
}

export interface PrivateUpload {
	clients: AccountClients
	name: string
	files: readonly File[]
	/** Minutes until it expires, 0 for never; unset keeps wisp's default. */
	expiryMinutes?: number
	signal?: AbortSignal
}

/** Uploads a private site. wisp keeps these itself, off the PDS, so the files go to wisp in one request. */
export function uploadPrivate({ clients, name, files, expiryMinutes, signal }: PrivateUpload) {
	const form = new FormData()
	form.append('name', name)
	if (expiryMinutes !== undefined) form.append('expiryMinutes', String(expiryMinutes))
	const paths = rootedUploadPaths(files)
	files.forEach((file, index) => {
		form.append('files', file, paths[index])
	})
	return postForm<PlaceWispV2PrivateSiteCreate.$output>(clients.wisp, 'place.wisp.v2.privateSite.create', form, signal)
}

const INVALID: Record<InvalidRule, string> = {
	not_a_file: 'one of those is not a file',
	missing_path: 'a file has no path',
	unsupported_path: 'a file path has characters a site cannot use (\\, :, "./" or "//")',
	reserved_path: 'a file path uses a reserved name',
	duplicate_path: 'two files share a path, or a file has the same name as a folder',
	bad_size: 'a file reported an impossible size',
	size_mismatch: 'a file changed while it was being uploaded',
	site_name: 'not a valid site name',
	quota: 'could not work out how much may be uploaded',
	wispignore_too_large: '.wispignore is too large',
	wispignore_too_many_patterns: '.wispignore has too many patterns',
	wispignore_unreadable: '.wispignore could not be read',
	same_site: 'a site cannot be copied onto itself',
}

/** True when the account's PDS, or a proxy in front of it, refused a file for its size. */
export const pdsRefusedSize = (error: unknown): boolean =>
	error instanceof SiteRecordsError
		? error.status === 413 || (error.kind === 'too_large' && error.step === 'upload_blob')
		: errorStatus(error) === 413

/** A deploy's failure as one line for the log. */
export function deployErrorText(error: unknown): string {
	if (!(error instanceof SiteRecordsError)) return errorText(error)
	switch (error.kind) {
		case 'invalid':
			return error.rule ? INVALID[error.rule] : 'those files cannot be uploaded'
		case 'too_large':
			return pdsRefusedSize(error) ? 'the pds refused a file for its size' : 'too large'
		case 'conflict':
			return 'the site changed while this was uploading, try again'
		case 'aborted':
			return 'stopped'
		case 'not_found':
			return 'that site is gone'
		case 'failed':
			if (pdsRefusedSize(error)) return 'the pds refused a file for its size'
			if (error.step === 'read_file') return 'a file could not be read'
			if (error.step === 'compress') return 'a file could not be compressed'
			if (error.step === 'upload_blob') return `the pds did not take a file${error.status ? ` (${error.status})` : ''}`
			return error.status ? `the pds answered ${error.status}, try again` : 'could not write the site, try again'
	}
}
