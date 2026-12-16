# Built-in functions

Complete signature reference for Magilingua's 52 builtins
(source of truth: `src/builtins.rs` names/effects +
`src/runtime.rs` `execute_builtin` semantics; checker arg
rules in `src/check.rs`). Effects gate before arguments
evaluate; wrong argument types are checker errors (E0302)
or, for values the checker cannot see, runtime traps (E0611).

Conventions: `T`/`K`/`V` are the caller's element/key/value
types. `Option<T>` is `None` or `Some(v)`. `Result<Ok, Err>`
is `Result.Ok(v)` / `Result.Err(e)`. Mutating builtins
(`push`, `pop`, `set`) and indexed assignment require a
`let mut` binding.

| Builtin | Signature | Effect | Notes |
| --- | --- | --- | --- |
| `print` | `print(s: Str) -> Nil` | io | Adds a trailing newline. Non-Str is a checker error; use `str(x)` first. |
| `str` | `str(x: Any) -> Str` | — | Display rendering (see below). |
| `type_of` | `type_of(x: Any) -> Str` | — | Rendered type label: `"Int"`, `"List<Int>"` (bare `"List"` when empty), the enum name for enum values, `"Fn"`, … |
| `len` | `len(x: Str \| List<T> \| Map<K,V>) -> Int` | — | Str counts Unicode scalar values, not bytes. |
| `push` | `push(xs: List<T>, v: T) -> Nil` | — | Mutates in place (shared). |
| `pop` | `pop(xs: List<T>) -> Option<T>` | — | `None` when empty. |
| `get` | `get(m: Map<K,V>, k: K) -> Option<V>` | — | Maps only; use `xs[i]` for lists. |
| `set` | `set(m: Map<K,V>, k: K, v: V) -> Nil` | — | Inserts/replaces. |
| `keys` | `keys(m: Map<K,V>) -> List<K>` | — | Sorted (BTree order). |
| `has` | `has(m: Map<K,V>, k: K) -> Bool` | — | Maps only (not lists). |
| `join` | `join(xs: List<Str>, sep: Str) -> Str` | — | Checker requires `List<Str>`; convert elements with `str(x)` first. |
| `split` | `split(s: Str, sep: Str) -> List<Str>` | — | Empty `sep` splits into chars. `split(text, "\n")` keeps empty pieces — `trim` + skip `""` for lines. |
| `trim` | `trim(s: Str) -> Str` | — | Whitespace both ends. |
| `contains` | `contains(s: Str, sub: Str) -> Bool` | — | Strings only — no list membership; hand-roll or use a map set. |
| `starts_with` | `starts_with(s: Str, prefix: Str) -> Bool` | — | |
| `ends_with` | `ends_with(s: Str, suffix: Str) -> Bool` | — | |
| `chars` | `chars(s: Str) -> List<Str>` | — | One-character strings. |
| `parse_int` | `parse_int(s: Str) -> Option<Int>` | — | Trims, then parses; `None` on failure. |
| `parse_float` | `parse_float(s: Str) -> Option<Float>` | — | As `parse_int`, plus non-finite results are rejected (`"inf"`/`"nan"` → `None`). |
| `abs` | `abs(n: Int) -> Int` (`abs(x: Float) -> Float`) | — | Int overflow traps E0601. |
| `min` / `max` | `min(a: T, b: T) -> T` (Int/Float only) | — | Same-type operands; `Str` is rejected by the checker (use `<` directly). |
| `range` | `range(a: Int, b: Int) -> List<Int>` | — | Materializes `[a, b)`; `for i in range(a, b)` is lazy. |
| `sort` | `sort(xs: List<T>) -> List<T>` (T = Int/Float/Str) | — | Returns a new ascending list; the input is unchanged. Float NaN traps E0611. Unannotated `[]` is E0302 (`List<Never>`) — annotate empty lists as usual. |
| `sort_by` | `sort_by(xs: List<T>, less: fn(T, T) -> Bool) -> List<T>` | (comparator's) | Stable sort by comparator (`less(a, b)` = a before b); input unchanged. Any element type. Comparator traps propagate. Named functions are not values — pass a lambda or `fn`-typed variable. |
| `parse_json` | `parse_json(s: Str) -> Result<Json, Str>` | — | Parses one JSON document. Malformed input, nesting deeper than 512, or more than 100,000 values is `Err` with a `json: ... at offset N` message (byte offset). Duplicate keys: last wins. Integer lexemes in `i64` range are `Int`; other numbers are finite `Float`. |
| `to_json` | `to_json(j: Json) -> Str` | — | Canonical JSON text: sorted object keys, compact separators, strings escaped. |
| `json_type` | `json_type(j: Json) -> Str` | — | `"null"`, `"bool"`, `"int"`, `"float"`, `"string"`, `"array"`, `"object"`. |
| `json_get` | `json_get(j: Json, key: Str) -> Option<Json>` | — | Object member; `None` for non-objects and missing keys. |
| `json_index` | `json_index(j: Json, i: Int) -> Option<Json>` | — | Array element (0-based); `None` out of range or for non-arrays. |
| `json_str` | `json_str(j: Json) -> Option<Str>` | — | `None` unless the value is a JSON string. |
| `json_int` | `json_int(j: Json) -> Option<Int>` | — | Only JSON integers; floats are `None` (no coercion). |
| `json_float` | `json_float(j: Json) -> Option<Float>` | — | Integers coerce to `Float`; others are `None`. |
| `json_bool` | `json_bool(j: Json) -> Option<Bool>` | — | |
| `json_len` | `json_len(j: Json) -> Option<Int>` | — | Array/object length; `None` for scalars. |
| `json_keys` | `json_keys(j: Json) -> Option<List<Str>>` | — | Object keys in sorted order; `None` for non-objects. |
| `json_null` | `json_null() -> Json` | — | The JSON null value. |
| `json_from_bool` | `json_from_bool(v: Bool) -> Json` | — | |
| `json_from_int` | `json_from_int(v: Int) -> Json` | — | |
| `json_from_float` | `json_from_float(v: Float) -> Json` | — | Non-finite floats (NaN, ±inf) trap E0611 — JSON cannot represent them. |
| `json_from_str` | `json_from_str(v: Str) -> Json` | — | |
| `json_array` | `json_array(xs: List<Json>) -> Json` | — | Copies the list into a JSON array. Traps E0607 if the result would nest deeper than 512. |
| `json_object` | `json_object(m: Map<Str, Json>) -> Json` | — | Copies the map into a JSON object (keys sorted on emission). Traps E0607 past depth 512. |
| `assert` | `assert(cond: Bool) -> Nil` | — | Traps E0503 with a fixed message. |
| `assert_eq` | `assert_eq(a: T, b: T) -> Nil` | — | Operands must have joinable (compatible) types, else E0302. Traps E0503 with rendered operands. |
| `panic` | `panic(msg: Str) -> Never` | — | Traps E0605; usable in any expression position. |
| `float` | `float(x: Int) -> Float` | — | Int only — identity on Float is a checker error (E0302). Strings: use `parse_float`. |
| `int` | `int(x: Float) -> Int` | — | Float only — identity on Int is a checker error (E0302). Truncates; out-of-range traps E0601. |
| `clock_ms` | `clock_ms() -> Int` | time | Milliseconds since epoch. |
| `rand_int` | `rand_int(low: Int, high: Int) -> Int` | rand | `[low, high)`; `low >= high` traps E0611. Seeded per run (`--seed`). |
| `read_file` | `read_file(path: Str) -> Result<Str, Str>` | fs | Confined to `--fs-root`; escapes trap E0703. |
| `write_file` | `write_file(path: Str, contents: Str) -> Result<Nil, Str>` | fs | Creates parent dirs inside the root. |

Display rendering (`str(x)`, interpolation, `print` payloads):
scalars plain; strings raw at top level, quoted inside
containers; containers `[a, b]`, maps `["k": v]` (empty map
`[]`), records `{ f: v }`, enums bare `Enum.Variant` or
with payloads `Enum.Variant(args)`,
`Option.Some(x)`, `Result.Ok(x)`, closures as bare `fn`.
JSON values render as canonical JSON text. Past depth 512
or 10,000 rendered nodes, subtrees elide to `…`.

## Syntax field notes (verified against the implementation)

- Logic is keywords: `and`, `or`, `not`. Symbolic `&&`/`||`
  are lexer errors and there is no `!` prefix negation
  (use `not`); `!=` inequality is a valid operator.
- `nil` is the Nil literal expression (e.g. a no-op match arm:
  `Option.None => nil`). An empty block arm (`Option.None => {}`)
  is also accepted as a no-op.
- **Forms that do not exist** (each was an agent's first-try guess;
  the corresponding diagnostic is shown, all verified on 0.1.0–0.3.0):
  - `var x = ...` — no `var` keyword; use `let mut x = ...` (E0207).
  - `List<Int>()` / `Map<Str, Int>()` constructors — containers are
    literals with an annotation in `let`: `let mut xs: List<Int> = []`.
    `List<Int>()` yields E0203; `Map<Str, Int>()` in a `let` binding
    yields E0207 (the comma in the type arguments terminates the
    statement), and E0203 where a comma is legal.
  - Method calls such as `s.len()`, `content.split("\n")`,
    `line.trim()` — builtins are free functions:
    `len(s)`, `split(content, "\n")`, `trim(line)` (E0304).
  - Tuple syntax `(a, b)` and tuple patterns `(Some(x), None)` —
    there are no tuples (use records or nested matches) (E0202).
  - Paren-less calls `print str(x)` — calls always use parentheses
    (E0207).
  - Lambda parameters need types and a return arrow:
    `fn(a: Str, b: Str) -> Bool { ... }`. Unannotated parameters
    are E0202; annotated parameters with the arrow omitted are
    E0308 (the body's type does not match the inferred `Nil`).
  - Statements inside a block are newline-separated with **no**
    trailing comma; the comma belongs after the arm's closing
    brace: `Option.Some(n) => { push(xs, n) },` (E0207).
- String escapes: `\n \t \r \0 \\ \" \{ \} \u{...}`.
  In interpolation `f"..."`, literal braces are `{{` / `}}`.
- Strings compare lexicographically with `<`, `==`, etc.
- Indexed assignment works: `xs[i] = v`, `m[k] = v`
  (target must be a mutable binding's container).
- Match arms may be blocks: `Result.Ok(v) => { ... },`.
  A match may be the sole statement of a block arm, e.g.
  `Option.Some(n) => { match get(m, k) { Option.Some(cur) => set(m, k, cur + n), Option.None => set(m, k, n), } },`.
- Wildcard payloads discard the value: `Result.Err(_)`,
  `Option.Some(_)`; bare `_` is the catch-all arm. Each payload
  slot can be discarded independently (`Tree.Node(_, _, _)`).
  Bindings named with a leading `_` (e.g. `_v`, `_unused`) are
  exempt from the unused-binding warning (W0001).
- `sort_by` comparators return true when the first argument
  should come first: ascending is `fn(a, b) -> Bool { a < b }`;
  composite keys chain conditions (length first, then value):
  `sort_by(words, fn(a: Str, b: Str) -> Bool { if len(a) < len(b) { true } else if len(a) > len(b) { false } else { a < b } })`.
- In `let` bindings, empty containers need an annotation
  (inference cannot guess the element type):
  `let mut xs: List<Int> = []`, `let mut m: Map<Str, Int> = [:]`.
- Declared `effects(...)` on `main`/helpers must cover the
  inferred set (E0403); undeclared is inferred and accepted.
  Runtime policy (`--allow`) is separate and always enforced.
- `for line in split(text, "\n")` yields a trailing empty
  piece when the text ends with a newline — the idiom is
  `trim` the piece and skip `""`.
