/**
 * Why something was taken down. A public reason is a label beside the `!takedown`. A private one is
 * in moderation_reasons and nowhere else: anybody can download the labels, and a label that says
 * "intimate pictures" would be a list of where to find them, because the owner's own server may
 * still have the files.
 */

export const PUBLIC_REASONS = ['phishing', 'malware', 'spam', 'mass-created'] as const
export type PublicReason = (typeof PUBLIC_REASONS)[number]

export const NCII = 'tools.ozone.report.defs#reasonSexualNCII' as const
export const CSAM = 'tools.ozone.report.defs#reasonChildSafetyCSAM' as const
/**
 * Everything without a label of its own. Without it, a `!takedown` that says nothing would only
 * ever mean one of the two above.
 */
export const OTHER = 'tools.ozone.report.defs#reasonOther' as const
/** Named as Bluesky's Ozone names them. */
export const PRIVATE_REASONS = [NCII, CSAM, OTHER] as const
export type PrivateReason = (typeof PRIVATE_REASONS)[number]

export type Reason = PublicReason | PrivateReason

export const isPublicReason = (value: unknown): value is PublicReason => PUBLIC_REASONS.some((known) => known === value)
export const isPrivateReason = (value: unknown): value is PrivateReason =>
	PRIVATE_REASONS.some((known) => known === value)
