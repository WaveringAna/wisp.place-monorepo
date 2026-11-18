/** A site rkey the dashboard accepts: the record-key characters, never a path. */
export function isValidSiteName(siteName: string): boolean {
	if (!siteName || typeof siteName !== 'string') return false
	if (siteName.length < 1 || siteName.length > 512) return false
	if (siteName === '.' || siteName === '..') return false
	if (siteName.includes('/') || siteName.includes('\\') || siteName.includes('\0')) return false
	return /^[a-zA-Z0-9._~:-]+$/.test(siteName)
}
