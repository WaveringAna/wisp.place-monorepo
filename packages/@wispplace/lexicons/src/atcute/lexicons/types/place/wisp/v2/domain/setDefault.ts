import type {} from "@atcute/lexicons";
import * as v from "@atcute/lexicons/validations";
import type {} from "@atcute/lexicons/ambient";

const _mainSchema = /*#__PURE__*/ v.procedure(
  "place.wisp.v2.domain.setDefault",
  {
    params: null,
    input: {
      type: "lex",
      schema: /*#__PURE__*/ v.object({
        /**
         * A wisp subdomain the caller holds, such as bunny.wisp.place.
         * @minLength 3
         * @maxLength 253
         */
        domain: /*#__PURE__*/ v.constrain(/*#__PURE__*/ v.string(), [
          /*#__PURE__*/ v.stringLength(3, 253),
        ]),
      }),
    },
    output: {
      type: "lex",
      schema: /*#__PURE__*/ v.object({
        domain: /*#__PURE__*/ v.string(),
        /**
         * The host site addresses of the default subdomain are under, such as sites.wisp.place for my-blog--bunny.sites.wisp.place.
         */
        sitesHost: /*#__PURE__*/ v.string(),
      }),
    },
  },
);

type main$schematype = typeof _mainSchema;

export interface mainSchema extends main$schematype {}

export const mainSchema = _mainSchema as mainSchema;

export interface $params {}
export interface $input extends v.InferXRPCBodyInput<mainSchema["input"]> {}
export interface $output extends v.InferXRPCBodyInput<mainSchema["output"]> {}

declare module "@atcute/lexicons/ambient" {
  interface XRPCProcedures {
    "place.wisp.v2.domain.setDefault": mainSchema;
  }
}
