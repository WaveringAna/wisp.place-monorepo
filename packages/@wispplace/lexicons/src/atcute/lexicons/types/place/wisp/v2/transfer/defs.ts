import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';

const _domainSubjectSchema = /*#__PURE__*/ v.object(
	{
		"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.transfer.defs#domainSubject")),
		/**
		 * A wisp subdomain or custom domain the sender holds.
		 * @minLength 3
		 * @maxLength 253
		 */
		"domain": /*#__PURE__*/ v.constrain(
			/*#__PURE__*/ v.string(),
			[/*#__PURE__*/ v.stringLength(3, 253)]
		),
	}
);
const _offerViewSchema = /*#__PURE__*/ v.object(
	{
		"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.transfer.defs#offerView")),
		"createdAt": /*#__PURE__*/ v.datetimeString(),
		"expiresAt": /*#__PURE__*/ v.datetimeString(),
		"recipient": /*#__PURE__*/ v.didString(),
		"sender": /*#__PURE__*/ v.didString(),
		get "subject"() {
			return /*#__PURE__*/ v.variant(
				[domainSubjectSchema, privateSiteSubjectSchema],
				true
			)
		},
	}
);
const _privateSiteSubjectSchema = /*#__PURE__*/ v.object({
	"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.transfer.defs#privateSiteSubject")),
	"siteId": /*#__PURE__*/ v.recordKeyString(),
});
type domainSubject$schematype = typeof _domainSubjectSchema;
type offerView$schematype = typeof _offerViewSchema;
type privateSiteSubject$schematype = typeof _privateSiteSubjectSchema;

export interface domainSubjectSchema extends domainSubject$schematype {}

export interface offerViewSchema extends offerView$schematype {}

export interface privateSiteSubjectSchema extends privateSiteSubject$schematype {}
export const domainSubjectSchema = _domainSubjectSchema as domainSubjectSchema;
export const offerViewSchema = _offerViewSchema as offerViewSchema;
export const privateSiteSubjectSchema = _privateSiteSubjectSchema as privateSiteSubjectSchema;

export interface DomainSubject extends v.InferInput<typeof domainSubjectSchema> {}

export interface OfferView extends v.InferInput<typeof offerViewSchema> {}

export interface PrivateSiteSubject extends v.InferInput<typeof privateSiteSubjectSchema> {}
