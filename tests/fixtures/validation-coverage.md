# Validation compatibility coverage

The October 6–7, 2026 audit reviewed the Laravel Classic test groups relevant to
Laravel Rust's current rules. The committed compatibility fixtures were originally
captured against Laravel Classic v13.34.0, with framework source at
`2c3294632cd68cbe35eaaa6f34fdd97087934098`.
The Rust suites compare complete error maps, or pass/fail for `distinct`, whose
error placement deliberately differs.

There are 4,472 generated cases across sixteen behavior fixture files, plus a
snapshot of all 96 default templates with a Laravel Classic equivalent. Fixtures
use representative input shapes and rule-specific boundaries instead of exhaustive
cross-products. Ordinary rules exercise nullable null input without repeating
non-null cases; implicit and conditional rules retain their presence distinctions.
Numeric parsing cases use one bound or reference, with separate below/equal/above
and precision cases. Date-time comparisons retain offset equivalence and
nanosecond boundaries rather than every pair of instants. UUID version/variant
coverage lives in the explicit Rust test; fixtures retain Classic messages and
canonical-syntax differences. Regex fixtures cover input conversion, polarity and
syntax differences without duplicating the regex crate's matching suite.

Application-flow tests, independent decimal divisibility checks and the default
message snapshot remain intact. Full error-map assertions and explicit Laravel Rust
policy overrides are retained. All fixtures are committed and consumed directly
by Rust tests, without PHP, Composer or external source checkouts.

| Classic tests reviewed | Rust coverage |
| --- | --- |
| `ValidationValidatorTest`: empty strings, empty existing attributes, nullable, nullable with implicit rules, required, string, failed presence checks, string max | `validation.json` and `tests/validation.rs`: missing/null/blank/false/zero, array/object shapes, PHP trim characters, Unicode lengths, inclusive limits, rule and decode errors |
| `ValidationValidatorTest`: min/max array branches, required_if, required_with, prohibited_if and `prohibitedRulesData`, confirmed | `validation-composition.json` and `tests/validation_composition.rs`: count boundaries, sparse/associative counts, active/inactive conditions, nullable requirements, actual-value messages, prohibited emptiness, strict confirmation |
| `ValidationValidatorTest::testValidateContains`; `ValidationRuleContainsTest` and `ValidationRuleDoesntContainTest`: collection values, strict comparisons, empty/nullable input and quoted parameters | `validation-membership.json` and `tests/validation_membership.rs`: 310 complete error-map comparisons with 8 explicit strict-contains differences. JSON/forms cover count boundaries, distinct, original numeric representations, typed maps, nullable entries, sparse/nested lists, rules inside `each`, aliases, labels, custom messages and bail. Whole-value equality, object key order, array/object shapes, duplicate and empty parameters are covered separately |
| `ValidationValidatorTest::testValidateList`, required-array-key tests and `ValidationArrayKeysRuleTest`: key allowlists, required keys, unexpected-key messages, numeric keys and shape | `validation-shapes.json` and `tests/validation_shapes.rs`: 395 complete error-map comparisons. JSON/forms cover original key order, dense/sparse/noncanonical indices, nullable maps, nested lists, literal dots/asterisks/empty keys, comma/quote parameters, aliases, labels, messages, bail and validation before serde discards unknown fields. Empty manual parameters and required-key null/blank presence are covered |
| `ValidationInvokableRuleTest`: pass/fail, explicit/default/implicit, access to data; `ValidationValidatorTest`: custom objects and implicit custom objects | `validation-rules.json` and `tests/validation_rules.rs`: callback execution, original values, root input, implicit and nullable behavior, duplicate messages, built-in required stopping subsequent rules |
| `ValidationValidatorTest`: nested required/required_if/required_with/confirmed, missing item fields, repeated parent/child names; `ValidationForEachTest`: recursion and null/empty lists | `validation-nested.json` and `tests/validation_classic.rs`: application requests with exact error maps, recursive rules, sibling scope isolation, sparse keys at multiple levels; existing generic/recursive and scalar list tests |
| `ValidationValidatorTest`: dotted keys, slash vulnerability, asterisks as input keys, empty keys | `tests/validation_classic.rs`: dotted keys cannot supply nested values; typed lists reject nonnumeric keys at the parent, including dots, asterisks, slashes and empty strings |
| `ValidationValidatorTest`: distinct, revalidation, validated data selection; `ValidationForEachTest`: segmented distinct rules | Strict distinct fixtures, reused-rule revalidation and object equality in `tests/validation_composition.rs`, per-list scoping in `tests/validation_classic.rs`, and typed struct output tests |
| `ValidationValidatorTest`: custom inline messages, attribute names, referenced attribute names, index and position replacement | `validation-messages.json` and `tests/validation_messages.rs`: 20 Classic cases, plus decoding metadata, aliases, independent collection/entry scopes, sparse form keys, custom-rule labels and literal parameters |
| `ValidationValidatorTest::testFailingOnce` and `Validator::shouldStopValidating` | `validation-bail.json`: 17 Classic cases for rule position, field isolation, required/nullable behavior and sparse entries; `tests/validation_async.rs` covers await order, request context, service failures, cancellation and typed child stopping |
| `ValidationValidatorTest`: accepted/declined and conditional variants, filled/present/missing families, remaining required/prohibited families, prohibits, text, choice, equality, digit and format rules | `validation-catalog.json` and `tests/validation_catalog.rs`: 2,146 Classic cases, plus JSON/form application flows and sparse typed-list references with aliases; `validation-default-messages.json` audits every built-in default and corresponding decoder message |
| `ValidationValidatorTest`: email syntax, international domains, URL protocols and valid/invalid URL providers | `validation-addresses.json` and `tests/validation_addresses.rs`: 138 cases, with explicit expected Rust errors for 13 policy differences; byte limits, Unicode mailboxes, parser repairs, scheme restrictions, JSON/form requests, sparse entries and custom messages |
| `ValidationValidatorTest`: regex, not_regex; `StrTest`: UUID versions, variants and nil | `validation-patterns.json` and `tests/validation_patterns.rs`: 142 cases comparing full error maps, with 8 explicit canonical-UUID/Rust-anchor overrides. JSON/form requests decode into UUID, ULID and IP types. Nullable input, sparse/nested lists, aliases, labels, messages, bail, invalid manual patterns and all UUID versions are covered. Macro tests reject invalid UUID versions, malformed regexes, look-around and backreferences, and verify compiled-pattern caching |
| `ValidationValidatorTest`: numeric branches of min, max and between | `validation-numeric.json` and `tests/validation_numeric.rs`: 176 Classic cases with numeric-only measurement; inclusive limits, signed/fractional input, scientific notation, large integer precision, forms, nullable entries and custom messages |
| `ValidationValidatorTest::testValidateDecimal`, `testValidateMultipleOf` and `multipleOfDataProvider` | `validation-decimals.json` and `tests/validation_decimals.rs`: 308 cases comparing full error maps, with explicit Rust errors for 10 JSON-number/finite-domain/raw-format differences. String prices, trailing zeroes, exact/range counts, zero/negative divisors, float remainder pitfalls, large integer precision and scientific notation are covered. Application tests cover JSON/forms, typed decoding, nullable/sparse/nested lists, aliases, labels, custom messages and bail. A separate matrix checks 1,760 divisibility cases against independent scaled integer arithmetic |
| `ValidationValidatorTest`: greater-than, less-than and inclusive comparison tests, numeric messages and placeholder replacement | `validation-comparisons.json` and `tests/validation_comparisons.rs`: 300 Classic cases comparing complete numeric error maps; missing/null references, nullable fields, signed/fractional/scientific input and large numbers. Application tests cover JSON/forms, typed decoding, defaults, aliases, dotted paths, nested/sparse list scopes, labels, custom messages and bail |
| `ValidationValidatorTest`: date and date-format tests, strict/weak before and after comparisons, referenced date labels | `validation-dates.json` and `tests/validation_dates.rs`: 250 cases comparing complete error maps, with explicit Rust errors for 44 parsing/reference policy differences. Leap years, impossible dates, canonical year limits, equality, nullable input, missing/malformed references, JSON/forms decoding into Jiff, aliases, dotted paths, nested/sparse list scopes, custom messages and bail are covered |
| `ValidationValidatorTest`: date parsing and time-zone offsets in before/after comparisons; `ValidatesAttributes::getDateTimestamp` whole-second comparison | `validation-datetime.json` and `tests/validation_datetime.rs`: 148 cases with explicit Rust errors for 41 format/reference/precision differences. RFC 3339 shape, offset equivalence, one-nanosecond boundaries, pre-epoch instants, timestamp range limits, mixed-kind rejection, JSON/forms decoding into Timestamp, UTC serialization, aliases, dotted references, nested/sparse list scopes, custom messages and bail are covered. The `datetime` default uses Classic's `date` template |
| `ValidationExceptionTest`: zero/one/two/three-message summaries; integration `RequestValidationTest`: success/failure | `src/validation/invalid_input.rs` summary tests and existing application validation tests for API, browser, form fragments and Inertia responses |

The audit also inspected the fluent string/array and required-if/prohibited-if
rule tests. Their builders and predicate forms are separate APIs; Laravel Rust's
corresponding supported behavior is covered by the matrices above. Existing
macro tests cover invalid declarations and unsupported serde transformations.
`tests/validation_time.rs` adds focused Rust coverage for timezone names and aliases,
date equality, alternate strftime formats, exact text and real date/time components,
JSON/forms, typed list scopes and default messages. Macro tests reject invalid formats.

## Deliberate differences

- Email accepts one mailbox with Unicode local parts and IDNA domains, without display names, comments, domain literals or controls. Local parts have a 64-byte limit; complete addresses have a 254-byte limit with an ASCII domain. URL defaults allow HTTP and HTTPS, require explicit `scheme://` plus a host, and reject parser syntax repairs. Neither rule performs network checks or rewrites input.
- Laravel Rust validates decoded types as well as rules. A nonoptional struct field
  can fail decoding when absent even if its ordinary rules skip missing input.
  `Option<T>` supplies nullable behavior. Defaults never replace submitted
  values before rules run.
- `nested` and `each` explicitly traverse typed children. A failed built-in
  presence or acceptance rule or any failing rule with `bail` stops that field and its
  descendants. A malformed object or list reports at its parent. Classic expands independent wildcard paths instead.
- Dots identify nested paths. The derive rejects literal dots in serde field
  names. Lists require numeric keys; associative map-entry traversal and
  escaped literal-dot paths are not provided.
- `same` and `different` preserve distinct JSON array and object shapes. Object
  key order matters in these comparisons, as in Classic strict array equality.
- Length and collection counts have separate rules. PHP numeric/file branches
  of overloaded `min` and `max` do not apply to them.
- `gt`, `gte`, `lt` and `lte` compare only numeric submitted values against field references, never string lengths, collection counts or file sizes. Numeric-looking paths always name fields rather than literal bounds. Missing, null and nonnumeric references fail; invalid references use their label in messages instead of falling back to another measurement. Custom messages also have the referenced label in `:other`.
- `decimal` counts plain numeric strings or the JSON decoder's available number text, rejecting scientific notation. JSON integral floats retain `.0`, unlike PHP's number-to-string conversion; strings preserve submitted zeroes. Raw decimal strings must match the whole format, without PCRE's terminal-newline allowance; request normalization runs first. `multiple_of` uses exact decimal digits and modular integer arithmetic within the same finite numeric input domain as bounds. Overflowing values such as `1e999`, zero divisors and nonfinite manual divisors fail; scientific exponents must fit `i64`.
- `date` requires a real `YYYY-MM-DD` Gregorian calendar date with a positive four-digit year. `datetime` requires RFC 3339 text with seconds and an explicit offset, including year `0000`, within Jiff's timestamp range. Leap seconds, more than nine fractional digits, offset-less times and named zone annotations are rejected. Before/after and equality rules compare scoped field references of the same kind; timestamps compare instants at nanosecond precision rather than Classic's whole-second precision. Relative dates, alternate formats in comparisons and literal bounds are not supported. Missing, null, malformed or mixed-kind references fail. Malformed submitted values on comparisons use `date`; the datetime format rule has its own `datetime` message key. `:date` and `:other` carry the referenced field's label.
- Conditional strings compare exactly; boolean and numeric expectations use
  the request decoder's conversions. Invalid values never use decoder recovery
  placeholders. References are relative to their declaring object.
- `distinct` compares raw JSON values strictly and reports on the collection.
  Object key order is ignored; duplicate nulls count. `distinct(email)` compares
  one field of each item in a single list and reports on each duplicate's path,
  skipping missing, null and blank values. PHP's loose comparison, `ignore_case`
  and grouping across nested wildcards are not provided.
- `contains` and `doesnt_contain` preserve configured JSON types and compare collection values strictly, ignoring object key order. Classic's `contains` compares loosely and its builders stringify parameters. Neither Rust rule traverses nested collections to find individual values.
- `allowed_keys` and `required_keys` use literal string keys for JSON objects and decimal indices for arrays. Dots and asterisks require no escaping. `list` checks original key order and canonical consecutive indices before decoding; empty arrays and objects pass.
- UUID rules consistently require canonical hyphenated text, including versioned checks, unlike Classic's more permissive versioned parser. Versions 1 through 8 require the RFC variant; 0 requires nil. Regex patterns use Rust syntax without PCRE delimiters or look-around/backreferences. Rust's default `$` rejects a terminal newline; `\A` and `\z` provide explicit whole-value anchors.
- `Valid<T>` returns the declared struct, including fields without annotations.
  Extra submitted keys follow serde's policy; map/value fields keep their
  contents. This differs from selecting an output array from validation rules.

## Unsupported Classic behavior

This audit does not claim coverage of Classic's entire validator. Multiple
comparison values for value-comparison conditional rules, custom confirmation names,
global fail-fast, dynamic `sometimes`, conditional exclusion,
associative traversal, database/file rules and the rest of the rule
catalog (including named-zone date-time validation and
cross-collection references) remain outside the current API. Custom rules currently return one
message on their field; Classic's multiple-message callbacks, alternate error
keys, validator mutation and translation APIs are not implemented. Translation catalogs, application-wide message overrides, deeper index placeholders and ordinal positions remain future work.

## Maintaining fixtures

Edit focused cases and expected error maps directly in the committed JSON files.
Keep expected results independent of the validator under test, preserve explicit
policy differences, and avoid rebuilding exhaustive cross-products. Run:

```sh
cargo test --test validation
cargo test --lib validation::
```
