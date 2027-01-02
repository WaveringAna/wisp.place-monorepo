import type { QueueView, ReportState } from '../moderation/types'

export type Route =
	| { kind: 'queue'; view: QueueView }
	| { kind: 'search'; q: string }
	| { kind: 'activity' }
	| { kind: 'reports'; state: ReportState }
	| { kind: 'report'; number: string }
	| { kind: 'account'; did: string }

const QUEUE_VIEWS: readonly string[] = ['flagged', 'pending', 'recent', 'reviewed']

/** Reads `location.hash`: #/flagged, #/search?q=..., #/activity, #/account/<did>, #/reports, #/report/<number>. */
export function parseRoute(hash: string): Route {
	const path = hash.replace(/^#\/?/, '')
	const [head = '', query = ''] = path.split('?', 2)
	if (QUEUE_VIEWS.includes(head)) return { kind: 'queue', view: head as QueueView }
	if (head === 'search') return { kind: 'search', q: new URLSearchParams(query).get('q') ?? '' }
	if (head === 'activity') return { kind: 'activity' }
	if (head === 'reports') return { kind: 'reports', state: 'open' }
	if (head === 'reports/closed') return { kind: 'reports', state: 'closed' }
	if (head.startsWith('report/')) return { kind: 'report', number: decodeURIComponent(head.slice('report/'.length)) }
	if (head.startsWith('account/')) {
		const did = decodeURIComponent(head.slice('account/'.length))
		if (did) return { kind: 'account', did }
	}
	return { kind: 'queue', view: 'flagged' }
}

export function formatRoute(route: Route): string {
	switch (route.kind) {
		case 'queue':
			return `#/${route.view}`
		case 'search':
			return route.q ? `#/search?${new URLSearchParams({ q: route.q })}` : '#/search'
		case 'activity':
			return '#/activity'
		case 'reports':
			return route.state === 'closed' ? '#/reports/closed' : '#/reports'
		case 'report':
			return `#/report/${encodeURIComponent(route.number)}`
		case 'account':
			return `#/account/${encodeURIComponent(route.did)}`
	}
}
