import { arr, compile, int, lit, nullable, obj, opt, str, tuple, union, type Static } from "@earendil-works/pi-schema";
import { formats } from "@earendil-works/pi-schema/formats";

type Equal<A, B> = (<T>() => T extends A ? 1 : 2) extends (<T>() => T extends B ? 1 : 2) ? true : false;
type Expect<T extends true> = T;

const message = union([
  obj({ kind: lit("text"), text: str() }),
  obj({ kind: lit("count"), counts: arr(int()), label: opt(nullable(str())) }),
]);
type Message = { kind: "text"; text: string } | { kind: "count"; counts: number[]; label?: string | null };
type BuilderUnions = Expect<Equal<Static<typeof message>, Message>>;
const pair = tuple([str(), arr(int())]);
type Tuples = Expect<Equal<Static<typeof pair>, [string, number[]]>>;

const strict = compile(message);
declare const input: unknown;
if (strict.check(input)) {
  type Narrowed = Expect<Equal<typeof input, Message>>;
}
const converted = compile(message, { formats, coerce: true }).parse(input);
if (converted.ok) {
  type Parsed = Expect<Equal<typeof converted.value, Message>>;
}
// @ts-expect-error The strict overload exposes validation without coercion.
strict.parse(input);
