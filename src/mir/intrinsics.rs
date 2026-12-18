//! Mangled names for MIR-level runtime intrinsics.
//!
//! Some sugar (string interpolation today) desugars during HIR-to-MIR
//! lowering into ordinary `Call` rvalues whose callee mangled name is
//! one of the constants below. The code generator recognizes these
//! names and rewrites each call into a direct call to the matching
//! `raven-runtime` C-ABI symbol. Keeping the names in one module lets
//! the lowering and the back-end agree without a circular dependency.

/// Concatenate two heap `String` values into a new heap `String`.
/// Lowers to `raven_string_concat`.
pub const STR_CONCAT: &str = "__raven_str_concat";

/// Concatenate 3 to 8 heap `String` values with one allocation, indexed by
/// argument count minus 3. An interpolation with several pieces lowers to
/// these instead of a chain of pairwise concatenations.
pub const STR_CONCAT_N: [&str; 6] = [
    "__raven_str_concat3",
    "__raven_str_concat4",
    "__raven_str_concat5",
    "__raven_str_concat6",
    "__raven_str_concat7",
    "__raven_str_concat8",
];

/// Compare two heap `String` values by content, yielding a `Bool`.
/// Lowers to `raven_string_eq`. The `==` operator uses the result
/// directly; `!=` negates it.
pub const STR_EQ: &str = "__raven_str_eq";

/// Lexicographically compare two heap `String` values, yielding an `Int`
/// that is negative, zero, or positive. Lowers to `raven_string_cmp`. The
/// `< <= > >=` operators compare the result against `0`.
pub const STR_CMP: &str = "__raven_str_cmp";

/// The index of a `String` among the keys of a string `match`, or `-1`.
/// The second operand is the table: each key as its byte length in decimal,
/// a `:`, and its bytes. Lowers to `raven_string_match`.
pub const STR_MATCH: &str = "__raven_str_match";

/// Render an `Int` as a heap `String`. Lowers to `raven_int_to_string`.
pub const INT_TO_STRING: &str = "__raven_int_to_string";

/// Byte length of a heap `String`, yielding an `Int`. The same intrinsic
/// the stdlib `String.length()` calls; the built-in `.len()`/`.is_empty()`
/// fast paths reuse it.
pub const STR_LEN: &str = "__str_len";

/// Render a `Bool` as a heap `String`. Lowers to
/// `raven_bool_to_string`.
pub const BOOL_TO_STRING: &str = "__raven_bool_to_string";

/// Render a `Float` as a heap `String`. Lowers to
/// `raven_float_to_string`.
pub const FLOAT_TO_STRING: &str = "__raven_float_to_string";

/// Render a `Char` as a heap `String`. Lowers to
/// `raven_char_to_string`.
pub const CHAR_TO_STRING: &str = "__raven_char_to_string";
