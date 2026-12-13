import {
  Optional, arr, bigint, bytes, compile, int, lit, nullable, obj, opt, recursive, str, tuple, union,
  unknown, unsafe, type Schema, type Static, type StaticObject, type Validator,
} from "@earendil-works/pi-schema";
import { Type, type Static as TypeBoxOwn } from "typebox";

type Equal<A, B> = (<T>() => T extends A ? 1 : 2) extends (<T>() => T extends B ? 1 : 2) ? true : false;
type Expect<T extends true> = T;

const props = { tag: lit("count"), counts: arr(int()), label: new Optional(nullable(str())) };
const request = union([obj({ tag: lit("text"), text: str() }), obj(props)]);
type Count = { tag: "count"; counts: number[]; label?: string | null };
type Request = { tag: "text"; text: string } | Count;
type Variant = Expect<Equal<Static<typeof request>, Request>>;
type Properties = Expect<Equal<StaticObject<typeof props>, Count>>;
// exact-option TS2375
const validCount: Count = { tag: "count", counts: [1], label: undefined };
// @ts-expect-error TS2322 Array members follow the declared branch.
const badCount: Static<typeof request> = { tag: "count", counts: ["1"] };
// @ts-expect-error TS2322 A required field cannot be omitted.
const missingCount: Static<typeof request> = { tag: "count" };

const pair = tuple([str(), arr(int())]);
type Pair = Expect<Equal<Static<typeof pair>, [string, number[]]>>;
// @ts-expect-error TS2322 A tuple's length is fixed.
const shortPair: Static<typeof pair> = ["name"];

type Tree = { label: string; children: Tree[] };
const tree = recursive<Tree>("tree", self => obj({ label: str(), children: arr(self) }));
type Recursive = Expect<Equal<Static<typeof tree>, Tree>>;
// @ts-expect-error TS2322 The callback must provide the selected recursive type.
recursive<Tree>("invalid-tree", self => obj({ label: int(), children: arr(self) }));

function validatorFor<S extends Schema>(schema: S): Validator<Static<S>> {
  return compile(schema);
}
function stringValidator<S extends Schema<string>>(schema: S): Validator<string> {
  return compile(schema);
}
declare const input: unknown;
const strict = validatorFor(request);
if (strict.check(input)) {
  type Narrowed = Expect<Equal<typeof input, Request>>;
  if (input.tag === "count") {
    const count: number | undefined = input.counts[0];
  }
  // @ts-expect-error TS2322 Narrowing gives Request, not string.
  const invalid: string = input;
}
const validated = stringValidator(str()).validate(input);
if (validated.ok) {
  type Validated = Expect<Equal<typeof validated.value, string>>;
}
// @ts-expect-error TS2339 The strict overload has no parse method.
strict.parse(input);
// @ts-expect-error TS2339 The strict overload has no coerce method.
strict.coerce(input);
const converting = compile(request, { coerce: true });
const parsed = converting.parse(input);
if (parsed.ok) {
  type Parsed = Expect<Equal<typeof parsed.value, Request>>;
}
// @ts-expect-error TS2322 Coerce alone returns unknown.
const unvalidated: Request = converting.coerce(input);
// @ts-expect-error TS2339 ParseResult requires checking its discriminant.
parsed.value;

const raw = { type: "string" } as const;
const rawChecked = compile(raw);
type Raw = Expect<Equal<Static<typeof raw>, unknown>>;
type UnknownBuilder = Expect<Equal<Static<ReturnType<typeof unknown>>, unknown>>;
if (rawChecked.check(input)) {
  type StillUnknown = Expect<Equal<typeof input, unknown>>;
  // @ts-expect-error TS2322 A raw declaration carries no string brand.
  const unchecked: string = input;
}
type Field = { subject: string };
const asserted = unsafe<Field>({ type: "integer" });
type Asserted = Expect<Equal<Static<typeof asserted>, Field>>;
type Unspecified = Expect<Equal<Static<ReturnType<typeof unsafe>>, unknown>>;
const assertedChecked = compile(asserted);
if (assertedChecked.check(input)) {
  type AssertedNarrowing = Expect<Equal<typeof input, Field>>;
  const subject: string = input.subject;
  // @ts-expect-error TS2339 The caller-selected brand controls the narrowed fields.
  input.other;
}
const assertedParsed = compile(asserted, { coerce: true }).parse(input);
if (assertedParsed.ok) {
  type AssertedParse = Expect<Equal<typeof assertedParsed.value, Field>>;
}
// @ts-expect-error TS2345 The parameter is a declaration object.
unsafe<Field>(42);
// @ts-expect-error TS2693 Static is a type-only export.
const runtimeStatic = Static;

const host = obj({ count: bigint({ minimum: 0n }), bytes: bytes({ minLength: 1 }), label: opt(str()) });
type Host = Expect<Equal<Static<typeof host>, { count: bigint; bytes: Uint8Array; label?: string }>>;
const validHost: Static<typeof host> = { count: 1n, bytes: new Uint8Array([1]) };
// @ts-expect-error TS2322 Bigint bounds take a native bigint.
bigint({ minimum: 0 });
// @ts-expect-error TS2740 An ordinary array is not a Uint8Array.
const badBytes: Static<ReturnType<typeof bytes>> = [1, 2];
// @ts-expect-error TS2322 A JavaScript number cannot stand for bigint.
const badBigint: Static<ReturnType<typeof bigint>> = 1;

const typeBox = Type.Object({
  tag: Type.Readonly(Type.Literal("native")),
  payload: Type.Optional(Type.Tuple([Type.BigInt(), Type.Undefined()])),
  values: Type.Record(Type.String(), Type.Union([Type.Integer(), Type.Null()])),
});
type TypeBoxObject = Expect<Equal<Static<typeof typeBox>, TypeBoxOwn<typeof typeBox>>>;
const typeBoxParsed = compile(typeBox, { coerce: true }).parse(input);
if (typeBoxParsed.ok) {
  type TypeBoxParsed = Expect<Equal<typeof typeBoxParsed.value, Static<typeof typeBox>>>;
  // @ts-expect-error TS2540 Readonly fields stay readonly.
  typeBoxParsed.value.tag = "native";
}
const typeBoxUnsafe = Type.Unsafe<Field>({ type: "integer" });
type TypeBoxAsserted = Expect<Equal<Static<typeof typeBoxUnsafe>, Field>>;
type TypeBoxUndefined = Expect<Equal<Static<ReturnType<typeof Type.Undefined>>, undefined>>;
// @ts-expect-error TS2322 The TypeBox Undefined kind does not permit null.
const wrongUndefined: Static<ReturnType<typeof Type.Undefined>> = null;
const intersection = Type.Intersect([Type.Object({ a: Type.String() }), Type.Object({ b: Type.String() })]);
type UnmappedTypeBoxKind = Expect<Equal<Static<typeof intersection>, unknown>>;
