const MINUTE = 60_000
const HOUR = 60 * MINUTE
const DAY = 24 * HOUR

export const plural = (count: number, noun: string) => `${count} ${noun}${count === 1 ? '' : 's'}`

/** A limit in round units, the way it is said: "200 MB", "1 GB". */
export function formatLimit(bytes: number): string {
	const megabytes = bytes / (1024 * 1024)
	if (megabytes >= 1024 && megabytes % 1024 === 0) return `${megabytes / 1024} GB`
	return megabytes >= 1 ? `${Math.round(megabytes)} MB` : `${Math.round(bytes / 1024)} KB`
}

export function formatBytes(bytes: number): string {
	if (bytes < 1024) return `${bytes} B`
	if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
	return `${(bytes / 1024 / 1024).toFixed(1)} MB`
}

/** Past this a month comes round again, and "oct 23" could be either year's. */
const MONTH_REPEATS = 330 * DAY

/**
 * A date as the column's other values are written, in the reader's own order: "oct 23" ("23 oct"),
 * and "oct 2025" once it is far enough back that the day no longer matters and the year does.
 * `10/23/2026` beside `18d ago` read as two kinds of thing.
 */
function shortDate(then: number, now: number, locale?: string): string {
	const format = new Intl.DateTimeFormat(
		locale,
		now - then < MONTH_REPEATS ? { day: 'numeric', month: 'short' } : { month: 'short', year: 'numeric' },
	)
	return format.format(then).toLowerCase()
}

/** Compact past-tense distance: "just now", "12m ago", "3h ago", "4d ago", then a date like "oct 23" or "oct 2025". */
export function timeAgo(at: number | string, now = Date.now(), locale?: string): string {
	const then = typeof at === 'number' ? at : Date.parse(at)
	const elapsed = Math.max(0, now - then)
	if (elapsed < MINUTE) return 'just now'
	if (elapsed < HOUR) return `${Math.floor(elapsed / MINUTE)}m ago`
	if (elapsed < DAY) return `${Math.floor(elapsed / HOUR)}h ago`
	if (elapsed < 30 * DAY) return `${Math.floor(elapsed / DAY)}d ago`
	return shortDate(then, now, locale)
}

export function expiresIn(expiresAt: string | null, now = Date.now()): string {
	if (!expiresAt) return 'never expires'
	const remaining = Date.parse(expiresAt) - now
	if (remaining <= 0) return 'expired'
	if (remaining < HOUR) return `expires in ${Math.ceil(remaining / MINUTE)}m`
	if (remaining < DAY) return `expires in ${Math.round(remaining / HOUR)}h`
	return `expires in ${Math.round(remaining / DAY)}d`
}
