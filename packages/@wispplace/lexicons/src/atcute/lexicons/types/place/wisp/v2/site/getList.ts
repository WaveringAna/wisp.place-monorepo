import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';
import type {} from '@atcute/lexicons/ambient';

const _mainSchema = /*#__PURE__*/ v.query(
	"place.wisp.v2.site.getList",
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
					get "sites"() {
						return /*#__PURE__*/ v.array(siteSummarySchema)
					},
				}
			),
		}
	}
);
const _siteAddressSchema = /*#__PURE__*/ v.object(
	{
		"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.site.getList#siteAddress")),
		/**
		 * The wisp subdomain the site answers under, such as bunny.wisp.place.
		 */
		"domain": /*#__PURE__*/ v.string(),
		/**
		 * True when the site chose this subdomain itself; false when it follows the account default.
		 */
		"pinned": /*#__PURE__*/ v.boolean(),
		"siteRkey": /*#__PURE__*/ v.recordKeyString(),
		/**
		 * The site's canonical URL, such as https://my-blog--bunny.sites.wisp.place/.
		 */
		"url": /*#__PURE__*/ v.genericUriString(),
	}
);
const _siteDomainSchema = /*#__PURE__*/ v.object(
	{
		"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.site.getList#siteDomain")),
		/**
		 * @minLength 3
		 * @maxLength 253
		 */
		"domain": /*#__PURE__*/ v.constrain(
			/*#__PURE__*/ v.string(),
			[/*#__PURE__*/ v.stringLength(3, 253)]
		),
		"kind": /*#__PURE__*/ v.literalEnum(["custom", "wisp"]),
		"status": /*#__PURE__*/ v.literalEnum(["pendingVerification", "verified"]),
		"verified": /*#__PURE__*/ v.boolean(),
	}
);
const _siteSummarySchema = /*#__PURE__*/ v.object(
	{
		"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.site.getList#siteSummary")),
		/**
		 * Where the site answers on a wisp subdomain. Absent when the caller holds no wisp subdomain; the site is then served at sites.<base host>/<did>/<siteRkey>/ only.
		 */
		get "address"() {
			return /*#__PURE__*/ v.optional(siteAddressSchema)
		},
		"createdAt": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.datetimeString()),
		/**
		 * @maxLength 200
		 */
		"displayName": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.constrain(
			/*#__PURE__*/ v.string(),
			[/*#__PURE__*/ v.stringLength(0, 200)]
		)),
		get "domains"() {
			return /*#__PURE__*/ v.array(siteDomainSchema)
		},
		/**
		 * True when the host gave up fetching some of the site's files; it answers 503 for them until the site is deployed again.
		 */
		"needsAttention": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.boolean()),
		/**
		 * CID of the place.wisp.fs record the cached site was built from, so a client can tell when its own deploy has landed.
		 */
		"recordCid": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.cidString()),
		"siteRkey": /*#__PURE__*/ v.recordKeyString(),
		"updatedAt": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.datetimeString()),
	}
);
type main$schematype = typeof _mainSchema;
type siteAddress$schematype = typeof _siteAddressSchema;
type siteDomain$schematype = typeof _siteDomainSchema;
type siteSummary$schematype = typeof _siteSummarySchema;

export interface mainSchema extends main$schematype {}

export interface siteAddressSchema extends siteAddress$schematype {}

export interface siteDomainSchema extends siteDomain$schematype {}

export interface siteSummarySchema extends siteSummary$schematype {}
export const mainSchema = _mainSchema as mainSchema;
export const siteAddressSchema = _siteAddressSchema as siteAddressSchema;
export const siteDomainSchema = _siteDomainSchema as siteDomainSchema;
export const siteSummarySchema = _siteSummarySchema as siteSummarySchema;

export interface SiteAddress extends v.InferInput<typeof siteAddressSchema> {}

export interface SiteDomain extends v.InferInput<typeof siteDomainSchema> {}

export interface SiteSummary extends v.InferInput<typeof siteSummarySchema> {}

export interface $params extends v.InferInput<mainSchema['params']> {}

export interface $output extends v.InferXRPCBodyInput<mainSchema['output']> {}
declare module '@atcute/lexicons/ambient' {
	interface XRPCQueries {
		"place.wisp.v2.site.getList": mainSchema;
	}
}
