import { DEFAULT_LABEL_VALUES } from './config'
import type { PublicReason } from './reasons'

/** The moderation account, whose repo holds the record. */
export const LABELER_DID = 'did:plc:25fzqofm2xkx27bcaicxbyxk'
export const LABELER_SERVICE = 'app.bsky.labeler.service'

const DEFINITIONS: Record<PublicReason, { severity: 'inform' | 'alert'; name: string; description: string }> = {
	spam: {
		severity: 'inform',
		name: 'Spam',
		description: 'A wisp.place site or account that publishes SEO, backlink, affiliate or advertising spam.',
	},
	'mass-created': {
		severity: 'inform',
		name: 'Mass-created',
		description: 'One of a batch of wisp.place accounts or sites created by the same operator.',
	},
	phishing: {
		severity: 'alert',
		name: 'Phishing',
		description:
			'A wisp.place site or account that pretends to be somebody else to get passwords, payment details or money.',
	},
	malware: {
		severity: 'alert',
		name: 'Malware',
		description: 'A wisp.place site or account that spreads harmful software.',
	},
}

/** What tells apps which labels to expect and how to show them. Only public values belong in it. */
export const labelerServiceRecord = (createdAt: string) => ({
	$type: LABELER_SERVICE,
	policies: {
		labelValues: [...DEFAULT_LABEL_VALUES],
		labelValueDefinitions: Object.entries(DEFINITIONS).map(([identifier, { severity, name, description }]) => ({
			identifier,
			severity,
			blurs: 'none',
			defaultSetting: 'warn',
			adultOnly: false,
			locales: [{ lang: 'en', name, description }],
		})),
	},
	subjectTypes: ['account', 'record'],
	subjectCollections: ['place.wisp.fs'],
	createdAt,
})
