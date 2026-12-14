import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';
import type {} from '@atcute/lexicons/ambient';

const _domainSummarySchema = /*#__PURE__*/ v.object(
	{
		"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.domain.getList#domainSummary")),
		/**
		 * Custom domains only: identifier used to construct the DNS challenge targets.
		 * @minLength 8
		 * @maxLength 64
		 */
		"challengeId": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.constrain(
			/*#__PURE__*/ v.string(),
			[/*#__PURE__*/ v.stringLength(8, 64)]
		)),
		/**
		 * Custom domains only: advisory CNAME target.
		 * @minLength 3
		 * @maxLength 253
		 */
		"cnameTarget": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.constrain(
			/*#__PURE__*/ v.string(),
			[/*#__PURE__*/ v.stringLength(3, 253)]
		)),
		/**
		 * Custom domains only: when the domain was claimed.
		 */
		"createdAt": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.datetimeString()),
		/**
		 * @minLength 3
		 * @maxLength 253
		 */
		"domain": /*#__PURE__*/ v.constrain(
			/*#__PURE__*/ v.string(),
			[/*#__PURE__*/ v.stringLength(3, 253)]
		),
		"kind": /*#__PURE__*/ v.literalEnum(["custom", "wisp"]),
		"lastCheckedAt": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.datetimeString()),
		"siteRkey": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.recordKeyString()),
		/**
		 * Wisp subdomains only: whether this is the default address for the caller's sites.
		 */
		"sitesDefault": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.boolean()),
		/**
		 * Wisp subdomains only: the host its site addresses are under, such as sites.wisp.place for my-blog--bunny.sites.wisp.place.
		 */
		"sitesHost": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.string()),
		"status": /*#__PURE__*/ v.literalEnum(["pendingVerification", "verified"]),
		/**
		 * Custom domains only: TXT hostname to set for ownership proof.
		 * @minLength 3
		 * @maxLength 253
		 */
		"txtName": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.constrain(
			/*#__PURE__*/ v.string(),
			[/*#__PURE__*/ v.stringLength(3, 253)]
		)),
		/**
		 * Custom domains only: TXT value to set for ownership proof.
		 */
		"txtValue": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.didString()),
		"verified": /*#__PURE__*/ v.boolean(),
		/**
		 * Custom domains only: the warning stored by the last DNS check, such as extra TXT records.
		 * @maxLength 1000
		 */
		"warning": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.constrain(
			/*#__PURE__*/ v.string(),
			[/*#__PURE__*/ v.stringLength(0, 1000)]
		)),
	}
);
const _mainSchema = /*#__PURE__*/ v.query(
	"place.wisp.v2.domain.getList",
	{
		"params": /*#__PURE__*/ v.object(
			{
				/**
				 * Read the primary database instead of a replica, for a client waiting to see its own change.
				 */
				"fresh": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.boolean()),
			}
		),
		"output": {
			"type": "lex",
			"schema": /*#__PURE__*/ v.object(
				{
					/**
					 * Domains owned by the caller DID.
					 */
					get "domains"() {
						return /*#__PURE__*/ v.array(domainSummarySchema)
					},
				}
			),
		}
	}
);
type domainSummary$schematype = typeof _domainSummarySchema;
type main$schematype = typeof _mainSchema;

export interface domainSummarySchema extends domainSummary$schematype {}

export interface mainSchema extends main$schematype {}
export const domainSummarySchema = _domainSummarySchema as domainSummarySchema;
export const mainSchema = _mainSchema as mainSchema;

export interface DomainSummary extends v.InferInput<typeof domainSummarySchema> {}

export interface $params extends v.InferInput<mainSchema['params']> {}

export interface $output extends v.InferXRPCBodyInput<mainSchema['output']> {}
declare module '@atcute/lexicons/ambient' {
	interface XRPCQueries {
		"place.wisp.v2.domain.getList": mainSchema;
	}
}
