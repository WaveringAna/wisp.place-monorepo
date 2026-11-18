import type {} from "@atcute/lexicons";
import * as v from "@atcute/lexicons/validations";
import type {} from "@atcute/lexicons/ambient";
import * as PlaceWispV2SiteGetList from "./getList.js";

const _mainSchema = /*#__PURE__*/ v.procedure("place.wisp.v2.site.setAddress", {
  params: null,
  input: {
    type: "lex",
    schema: /*#__PURE__*/ v.object({
      /**
       * A wisp subdomain the caller holds, such as bunny.wisp.place. Omit to follow the account's default subdomain.
       * @minLength 3
       * @maxLength 253
       */
      domain: /*#__PURE__*/ v.optional(
        /*#__PURE__*/ v.constrain(/*#__PURE__*/ v.string(), [
          /*#__PURE__*/ v.stringLength(3, 253),
        ]),
      ),
      /**
       * The caller's place.wisp.fs record key. The site does not have to be cached yet.
       */
      siteRkey: /*#__PURE__*/ v.recordKeyString(),
    }),
  },
  output: {
    type: "lex",
    schema: /*#__PURE__*/ v.object({
      /**
       * Where the site now answers. Absent only when the domain was omitted and the caller holds no wisp subdomain.
       */
      get address() {
        return /*#__PURE__*/ v.optional(
          PlaceWispV2SiteGetList.siteAddressSchema,
        );
      },
      siteRkey: /*#__PURE__*/ v.recordKeyString(),
    }),
  },
});

type main$schematype = typeof _mainSchema;

export interface mainSchema extends main$schematype {}

export const mainSchema = _mainSchema as mainSchema;

export interface $params {}
export interface $input extends v.InferXRPCBodyInput<mainSchema["input"]> {}
export interface $output extends v.InferXRPCBodyInput<mainSchema["output"]> {}

declare module "@atcute/lexicons/ambient" {
  interface XRPCProcedures {
    "place.wisp.v2.site.setAddress": mainSchema;
  }
}
