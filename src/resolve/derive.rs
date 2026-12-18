//! Compile-time `@derive(...)` expansion.
//!
//! A `@derive(Eq, Hash, ToString, Debug)` attribute on a struct or enum
//! asks the compiler to synthesize the corresponding trait impls instead
//! of the user hand writing `equals`/`hash`/`to_string`/`debug`. This pass
//! runs after stdlib expansion and before resolution, so the generated
//! impls flow through resolve, type checking, HIR, MIR, and codegen exactly
//! like a hand written impl.
//!
//! The generated impls are produced as Raven source text and re-parsed,
//! mirroring how the stdlib itself is merged. The implicit `Eq`, `Hash`, and
//! `ToString` impls every type gets are built as AST instead (`derive_ast.rs`). The generated bodies call the
//! field and payload types' own trait methods (`equals`, `hash`,
//! `to_string`, `debug`), so a field type must itself implement the derived
//! trait, which the type checker verifies. For a generic type the synthesized
//! impl carries the per-parameter bound for the trait being derived, for
//! example `impl<A: Eq, B: Eq> Eq for Pair<A, B>`.
//!
//! See `docs/specs/derive.md` for the syntax, the generated-impl shapes,
//! and the formatting conventions.

use crate::ast::{
    Decl, DeclKind, Enum, EnumVariant, File, GenericParam, ImplicitType, Struct, Type, TypeKind,
    TypePath, VariantPayload,
};
use crate::error::{RavenError, ResolveError};
use crate::lexer::Lexer;
use crate::parser::parse;
use crate::span::Span;

thread_local! {
    /// The `(type span, trait)` pairs that [`add_implicit_derives`] added, so
    /// [`expand_derives`] can generate those impls under an implicit label.
    static IMPLICIT_ADDED: std::cell::RefCell<std::collections::HashSet<ImplicitKey>> =
        Default::default();
}

/// The pseudo-file label prefix of implicitly derived impls. The type checker
/// checks their bodies only once some checked code needs them.
pub const IMPLICIT_LABEL: &str = "<implicit";

/// Whether `span` lies in the generated source of an implicitly derived impl.
pub fn is_implicit_span(span: &Span) -> bool {
    span.file
        .to_str()
        .is_some_and(|f| f.starts_with(IMPLICIT_LABEL))
}

pub(crate) fn clear_implicit() {
    IMPLICIT_ADDED.with(|s| s.borrow_mut().clear());
}

type ImplicitKey = (std::sync::Arc<std::path::PathBuf>, usize, usize);

fn implicit_key(span: &Span, trait_name: &str) -> Option<ImplicitKey> {
    let t = IMPLICIT.iter().position(|t| *t == trait_name)?;
    Some((span.file.clone(), span.start, t))
}

fn is_implicit(span: &Span, trait_name: &str) -> bool {
    implicit_key(span, trait_name).is_some_and(|k| IMPLICIT_ADDED.with(|s| s.borrow().contains(&k)))
}

/// The traits this pass can derive.
const SUPPORTED: &[&str] = &[
    "Eq", "Ord", "Hash", "ToString", "Debug", "ToJson", "FromJson",
];

/// Whether a derive of `trait_name` is present on any type in `file`.
fn any_derive(file: &File, trait_name: &str) -> bool {
    file.items.iter().any(|d| match &d.kind {
        DeclKind::Struct(s) => s.derives.iter().any(|t| t == trait_name),
        DeclKind::Enum(e) => e.derives.iter().any(|t| t == trait_name),
        _ => false,
    })
}

/// Whether `file` requests `@derive(Debug)` on any type. The `Debug` trait
/// lives in `std/fmt`, not the prelude, so the expander force-merges that
/// module when a derive needs it.
pub fn needs_fmt_module(file: &File) -> bool {
    any_derive(file, "Debug")
}

/// Whether `file` requests `@derive(ToJson)` or `@derive(FromJson)` on any
/// type. Those traits and the `JsonValue` tree live in `std/json` (which
/// itself pulls in `std/error` and `std/collections`), so the expander
/// force-merges `std/json` when a derive needs it, mirroring how `Debug`
/// force-merges `std/fmt`.
pub fn needs_json_module(file: &File) -> bool {
    any_derive(file, "ToJson") || any_derive(file, "FromJson")
}

/// Append a synthesized impl for every `@derive(...)` request in `items` to
/// `combined`. Returns whether any derive needs the shared JSON helper free
/// functions, so the caller can emit them exactly once for the whole program
/// (see [`json_helper_decls`]); a derive over a single set of items is one of
/// several such calls (the user's items plus every merged module), so emitting
/// the helpers here would declare them several times. Returns an error if a
/// derive names an unsupported trait or a type the slice cannot derive (a
/// struct enum variant payload).
///
/// `source_label` is the pseudo-file the generated source is lexed under. Each
/// call must pass a distinct label (the per-module key, the user file, the
/// helpers), because identifier use-sites are keyed by `(file, byte range)`:
/// two generated sources both labeled `<derive>` start at byte zero and their
/// line-one identifiers would collide on that key.
/// What an implicit body needs of a class: its name, generics and fields.
fn recipe_struct(s: &Struct) -> std::sync::Arc<ImplicitType> {
    let fields = s
        .fields
        .iter()
        .map(|f| crate::ast::StructField {
            name: f.name.clone(),
            ty: f.ty.clone(),
            default: None,
            span: f.span.clone(),
        })
        .collect();
    std::sync::Arc::new(ImplicitType::Struct(Struct {
        name: s.name.clone(),
        generics: s.generics.clone(),
        fields,
        derives: Vec::new(),
        repr_c: s.repr_c,
        is_class: s.is_class,
        methods: Vec::new(),
        consts: Vec::new(),
        implements: Vec::new(),
        base: None,
        abstract_methods: Vec::new(),
        nested: Vec::new(),
        name_span: s.name_span.clone(),
        span: s.span.clone(),
    }))
}

fn recipe_enum(e: &Enum) -> std::sync::Arc<ImplicitType> {
    std::sync::Arc::new(ImplicitType::Enum(Enum {
        name: e.name.clone(),
        generics: e.generics.clone(),
        variants: e.variants.clone(),
        derives: Vec::new(),
        methods: Vec::new(),
        span: e.span.clone(),
    }))
}

pub fn expand_derives(
    items: &[Decl],
    combined: &mut Vec<Decl>,
    source_label: &str,
) -> Result<bool, RavenError> {
    let mut generated = String::new();
    let mut implicit = String::new();
    let implicit_label = format!(
        "{IMPLICIT_LABEL}{}",
        source_label.strip_prefix('<').unwrap_or(source_label)
    );
    // Implicit impls of plain (not nested) types are built as AST directly.
    let mut builder = super::derive_ast::Builder::new(&implicit_label);
    let mut built = Vec::new();
    let direct = |name: &str, trait_name: &str, span: &Span| {
        !name.contains('.') && IMPLICIT.contains(&trait_name) && is_implicit(span, trait_name)
    };
    let mut needs_json_helpers = false;
    for decl in items {
        let mut recipe_ty: Option<std::sync::Arc<ImplicitType>> = None;
        match &decl.kind {
            DeclKind::Struct(s) if !s.derives.is_empty() => {
                for trait_name in &s.derives {
                    check_supported(trait_name, &decl.span)?;
                    if trait_name == "ToJson" || trait_name == "FromJson" {
                        needs_json_helpers = true;
                    }
                    if direct(&s.name, trait_name, &decl.span) {
                        let ty = recipe_ty.get_or_insert_with(|| recipe_struct(s));
                        built.push(builder.stub_impl(ty, trait_name));
                        continue;
                    }
                    let out = if is_implicit(&decl.span, trait_name) {
                        &mut implicit
                    } else {
                        &mut generated
                    };
                    out.push_str(&struct_impl(s, trait_name));
                    out.push('\n');
                }
            }
            DeclKind::Enum(e) if !e.derives.is_empty() => {
                for trait_name in &e.derives {
                    check_supported(trait_name, &decl.span)?;
                    if trait_name == "ToJson" || trait_name == "FromJson" {
                        needs_json_helpers = true;
                    }
                    if direct(&e.name, trait_name, &decl.span) {
                        let ty = recipe_ty.get_or_insert_with(|| recipe_enum(e));
                        built.push(builder.stub_impl(ty, trait_name));
                        continue;
                    }
                    let out = if is_implicit(&decl.span, trait_name) {
                        &mut implicit
                    } else {
                        &mut generated
                    };
                    out.push_str(&enum_impl(e, trait_name, &decl.span)?);
                    out.push('\n');
                }
            }
            _ => {}
        }
    }
    // The source-built implicit impls share the label, so their spans start
    // past the built ones.
    if !implicit.is_empty() {
        implicit.insert_str(0, &" ".repeat(builder.used()));
    }
    for (text, label) in [
        (generated, source_label),
        (implicit, implicit_label.as_str()),
    ] {
        if text.is_empty() {
            continue;
        }
        let tokens = Lexer::new(text, std::path::PathBuf::from(label))
            .tokenize()
            .map_err(|e| derive_error(format!("lex: {e}")))?;
        let mut parsed = parse(&tokens).map_err(|e| derive_error(format!("parse: {e}")))?;
        let nested: std::collections::HashSet<String> = items
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Struct(s) => Some(&s.name),
                DeclKind::Enum(e) => Some(&e.name),
                _ => None,
            })
            .filter(|n| n.contains('.'))
            .cloned()
            .collect();
        if !nested.is_empty() {
            crate::parser::nested::qualify(&mut parsed.items, &nested);
        }
        combined.extend(parsed.items);
    }
    combined.extend(built);
    Ok(needs_json_helpers)
}

/// The reserved name prefix for the free helper functions a `@derive`
/// expansion emits (see [`json_helper_decls`]). A user declaration may not use
/// it, or it would collide with a generated helper.
pub const HELPER_PREFIX: &str = "raven_derive_";

/// Reject a user-written top-level declaration whose name uses the reserved
/// derive-helper prefix. The generated helpers are global free functions with
/// fixed names, so a user declaration of the same name collided with them; this
/// reports a clear reserved-name error at the user's declaration instead of a
/// confusing "declared multiple times" pointing at the synthetic
/// `<derive-helpers>` source.
pub fn reject_reserved_helper_names(file: &File) -> Result<(), RavenError> {
    for decl in &file.items {
        let name = match &decl.kind {
            DeclKind::Function(f) => &f.name,
            DeclKind::Let(l) => &l.name,
            DeclKind::Const(c) => &c.name,
            DeclKind::Struct(s) => &s.name,
            DeclKind::Enum(e) => &e.name,
            DeclKind::Trait(t) => &t.name,
            _ => continue,
        };
        if name.starts_with(HELPER_PREFIX) {
            return Err(RavenError::resolve(
                ResolveError::Other(format!(
                    "the name `{name}` is reserved: names beginning with `{HELPER_PREFIX}` are used by derived trait implementations"
                )),
                decl.span.clone(),
            ));
        }
    }
    Ok(())
}

/// The stdlib types derived JSON code names. Generated source spells them with
/// the reserved prefix so a user's own `Error` or `JsonValue` cannot capture
/// them; the merge maps each back to the stdlib type's final name.
const STD_NAMES: [(&str, &str); 2] = [("Error", "error"), ("JsonValue", "json")];

pub fn std_name_renames(
    shadowed: &std::collections::HashMap<String, String>,
    clash: &std::collections::HashSet<String>,
) -> std::collections::HashMap<String, String> {
    STD_NAMES
        .iter()
        .map(|(name, module)| {
            let target = match shadowed.get(*name) {
                Some(t) => t.clone(),
                None if clash.contains(*name) => super::stdlib::mangle_stdlib_fn(module, name),
                None => name.to_string(),
            };
            (format!("{HELPER_PREFIX}{name}"), target)
        })
        .collect()
}

/// The shared JSON derive helper free functions, parsed into declarations.
///
/// The derived `from_json` bodies call these by bare name, and a bundled
/// stdlib free function is namespaced (`std.json.f`) and so unreachable by its
/// bare name from generated source. They are global free functions with fixed
/// names, so the caller emits them exactly once per program (when any
/// `@derive(ToJson|FromJson)` is present); a second copy would be a duplicate
/// declaration. See [`expand_derives`], which reports when they are needed.
pub fn json_helper_decls() -> Result<Vec<Decl>, RavenError> {
    // A distinct label from every `expand_derives` source so the helper
    // identifiers' `(file, byte range)` use-site keys cannot collide with an
    // impl's.
    let path = std::path::PathBuf::from("<derive-helpers>");
    let tokens = Lexer::new(JSON_HELPERS.to_string(), path)
        .tokenize()
        .map_err(|e| derive_error(format!("lex: {e}")))?;
    let parsed = parse(&tokens).map_err(|e| derive_error(format!("parse: {e}")))?;
    Ok(parsed.items)
}

fn check_supported(trait_name: &str, span: &crate::span::Span) -> Result<(), RavenError> {
    if SUPPORTED.contains(&trait_name) {
        Ok(())
    } else {
        Err(RavenError::resolve(
            ResolveError::Other(format!(
                "cannot derive `{trait_name}`: supported traits are Eq, Ord, Hash, ToString, Debug, ToJson, FromJson"
            )),
            span.clone(),
        ))
    }
}

/// Render the impl header generics and the self type, applying the derived
/// trait as a bound on every type parameter. `struct Pair<A, B>` derived for
/// `Eq` yields the header pieces `<A: Eq, B: Eq>` and `Pair<A, B>`.
fn impl_head(name: &str, generics: &[GenericParam], trait_name: &str) -> (String, String) {
    if generics.is_empty() {
        return (String::new(), name.to_string());
    }
    // Keep the type's own bounds too: `Set[T: Eq + Hash]` derives as
    // `impl[T: Eq + Hash + ToString]`.
    let bounds: Vec<String> = generics
        .iter()
        .map(|g| {
            let mut names: Vec<String> = g
                .bounds
                .iter()
                .filter_map(|b| b.segments.last().map(|s| s.name.clone()))
                .filter(|b| b != trait_name)
                .collect();
            names.push(trait_name.to_string());
            format!("{}: {}", g.name, names.join(" + "))
        })
        .collect();
    let args: Vec<String> = generics.iter().map(|g| g.name.clone()).collect();
    (
        format!("[{}]", bounds.join(", ")),
        format!("{name}[{}]", args.join(", ")),
    )
}

pub(super) fn struct_impl(s: &Struct, trait_name: &str) -> String {
    let (gen, self_ty) = impl_head(&s.name, &s.generics, trait_name);
    let body = match trait_name {
        "Eq" => struct_eq_body(s, &self_ty),
        "Ord" => struct_ord_body(s, &self_ty),
        "Hash" => struct_hash_body(s),
        "ToString" => struct_to_string_body(s, "to_string"),
        "Debug" => struct_to_string_body(s, "debug"),
        "ToJson" => struct_to_json_body(s),
        "FromJson" => struct_from_json_body(s, &self_ty),
        _ => unreachable!("checked by check_supported"),
    };
    format!("impl{gen} {trait_name} for {self_ty} {{\n{body}}}\n")
}

fn struct_eq_body(s: &Struct, self_ty: &str) -> String {
    // The `other` parameter is annotated with the concrete self type rather
    // than `Self`: the type checker does not yet accept `Self` as a non
    // receiver parameter type in a method signature.
    if s.fields.is_empty() {
        return format!("    fun equals(self, other: {self_ty}) -> bool {{ return true }}\n");
    }
    let parts: Vec<String> = s
        .fields
        .iter()
        .map(|f| format!("self.{0}.equals(other.{0})", f.name))
        .collect();
    // The identity check first makes `x == x` constant time and stops a
    // cycle that leads back to the same object.
    format!(
        "    fun equals(self, other: {self_ty}) -> bool {{ return self.__id() == other.__id() or ({}) }}\n",
        parts.join(" and ")
    )
}

/// Compare a struct field by field in declaration order, returning the first
/// non-zero field comparison and 0 when every field is equal. Each field type
/// must implement `Ord`.
fn struct_ord_body(s: &Struct, self_ty: &str) -> String {
    if s.fields.is_empty() {
        return format!("    fun compare(self, other: {self_ty}) -> int {{ return 0 }}\n");
    }
    let mut body = format!("    fun compare(self, other: {self_ty}) -> int {{\n");
    for (i, f) in s.fields.iter().enumerate() {
        let decl = if i == 0 { "var c" } else { "c" };
        body.push_str(&format!(
            "        {decl} = self.{0}.compare(other.{0})\n        if c != 0 {{ return c }}\n",
            f.name
        ));
    }
    body.push_str("        return 0\n    }\n");
    body
}

/// Whether a field type names the class `name` itself, so a value can hold
/// itself through it.
pub(super) fn type_mentions(ty: &Type, name: &str) -> bool {
    match &ty.kind {
        TypeKind::Path(p) | TypeKind::Dyn(p) => p
            .segments
            .iter()
            .any(|s| s.name == name || s.generics.iter().any(|g| type_mentions(g, name))),
        TypeKind::Optional(t) => type_mentions(t, name),
        TypeKind::Function { params, ret } => {
            params.iter().any(|p| type_mentions(p, name)) || type_mentions(ret, name)
        }
        TypeKind::Unit => false,
    }
}

fn struct_hash_body(s: &Struct) -> String {
    let mut body = String::from("    fun hash(self) -> int {\n        var h = 17\n");
    // A field that can lead back to this class is left out, so hashing a
    // cyclic object ends.
    for f in s.fields.iter().filter(|f| !type_mentions(&f.ty, &s.name)) {
        body.push_str(&format!("        h = h * 31 + self.{}.hash()\n", f.name));
    }
    body.push_str("        return h\n    }\n");
    body
}

/// Build a `to_string` or `debug` body for a struct. `method` is the field
/// formatter to call (`to_string` for readable output, `debug` for quoted
/// output). The output shape is `TypeName { field: value, ... }`.
fn struct_to_string_body(s: &Struct, method: &str) -> String {
    let fn_name = if method == "debug" {
        "debug"
    } else {
        "to_string"
    };
    if s.fields.is_empty() {
        return format!(
            "    fun {fn_name}(self) -> str {{ return \"{}\" }}\n",
            s.name
        );
    }
    let mut parts = Vec::new();
    for f in &s.fields {
        let inner = if method == "to_string" {
            "repr"
        } else {
            method
        };
        parts.push(format!("{0}: ${{self.{0}.{inner}()}}", f.name));
    }
    if !s.fields.iter().any(|f| type_mentions(&f.ty, &s.name)) {
        return format!(
            "    fun {fn_name}(self) -> str {{ return \"{} {{ {} }}\" }}\n",
            s.name,
            parts.join(", ")
        );
    }
    // A class that can hold itself prints `Name { ... }` when it meets
    // itself again, as Python's dataclass repr does.
    format!(
        "    fun {fn_name}(self) -> str {{\n        if not __repr_enter(self.__id()) {{ return \"{0} {{ ... }}\" }}\n        let s = \"{0} {{ {1} }}\"\n        __repr_leave(self.__id())\n        return s\n    }}\n",
        s.name,
        parts.join(", ")
    )
}

pub(super) fn enum_impl(
    e: &Enum,
    trait_name: &str,
    span: &crate::span::Span,
) -> Result<String, RavenError> {
    // A struct enum variant (named-field payload) is out of scope here:
    // a readable derive for it needs field-by-field projection that the
    // tuple path does not cover, so reject it with a clear message rather
    // than emit a wrong impl.
    for v in &e.variants {
        if let VariantPayload::Struct(_) = v.payload {
            return Err(RavenError::resolve(
                ResolveError::Other(format!(
                    "cannot derive `{trait_name}` for enum `{}`: named-field variant `{}` is not supported yet",
                    e.name, v.name
                )),
                span.clone(),
            ));
        }
    }
    let (gen, self_ty) = impl_head(&e.name, &e.generics, trait_name);
    let body = match trait_name {
        "Eq" => enum_eq_body(e, &self_ty),
        "Ord" => enum_ord_body(e, &self_ty),
        "Hash" => enum_hash_body(e),
        "ToString" => enum_to_string_body(e, "to_string"),
        "Debug" => enum_to_string_body(e, "debug"),
        "ToJson" => enum_to_json_body(e),
        "FromJson" => enum_from_json_body(e, &self_ty),
        _ => unreachable!("checked by check_supported"),
    };
    Ok(format!(
        "impl{gen} {trait_name} for {self_ty} {{\n{body}}}\n"
    ))
}

/// Number of positional payload slots a variant carries.
pub(super) fn variant_arity(v: &EnumVariant) -> usize {
    match &v.payload {
        VariantPayload::Unit => 0,
        VariantPayload::Tuple(tys) => tys.len(),
        VariantPayload::Struct(fields) => fields.len(),
    }
}

fn enum_eq_body(e: &Enum, self_ty: &str) -> String {
    let mut body = format!(
        "    fun equals(self, other: {self_ty}) -> bool {{\n        return match self {{\n"
    );
    for v in &e.variants {
        let n = variant_arity(v);
        if n == 0 {
            body.push_str(&format!(
                "            case {0} {{ match other {{ case {0} {{ true }} case _ {{ false }} }} }}\n",
                v.name
            ));
        } else {
            let a_binds: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
            let b_binds: Vec<String> = (0..n).map(|i| format!("b{i}")).collect();
            let cmp: Vec<String> = (0..n).map(|i| format!("a{i}.equals(b{i})")).collect();
            body.push_str(&format!(
                "            case {0}({1}) {{ match other {{ case {0}({2}) {{ {3} }} case _ {{ false }} }} }}\n",
                v.name,
                a_binds.join(", "),
                b_binds.join(", "),
                cmp.join(" and ")
            ));
        }
    }
    body.push_str("        }\n    }\n");
    body
}

/// Compare an enum by variant order first, then by payload for the same
/// variant: a variant declared earlier sorts before a later one, and two values
/// of the same variant compare their payload slots in order. Each payload type
/// must implement `Ord`. The inner `match` lists every variant explicitly so it
/// stays exhaustive.
fn enum_ord_body(e: &Enum, self_ty: &str) -> String {
    let mut body = format!(
        "    fun compare(self, other: {self_ty}) -> int {{\n        return match self {{\n"
    );
    for (i, v) in e.variants.iter().enumerate() {
        let n = variant_arity(v);
        let self_pat = if n == 0 {
            v.name.clone()
        } else {
            let binds: Vec<String> = (0..n).map(|k| format!("a{k}")).collect();
            format!("{}({})", v.name, binds.join(", "))
        };
        body.push_str(&format!("            case {self_pat} {{ match other {{\n"));
        for (j, w) in e.variants.iter().enumerate() {
            let m = variant_arity(w);
            let other_pat = if m == 0 {
                w.name.clone()
            } else if j == i {
                let binds: Vec<String> = (0..m).map(|k| format!("b{k}")).collect();
                format!("{}({})", w.name, binds.join(", "))
            } else {
                let wilds: Vec<String> = (0..m).map(|_| "_".to_string()).collect();
                format!("{}({})", w.name, wilds.join(", "))
            };
            if j < i {
                body.push_str(&format!("                case {other_pat} {{ 1 }}\n"));
            } else if j > i {
                body.push_str(&format!("                case {other_pat} {{ -1 }}\n"));
            } else if n == 0 {
                body.push_str(&format!("                case {other_pat} {{ 0 }}\n"));
            } else {
                let mut blk = String::from("{\n");
                for k in 0..n {
                    let decl = if k == 0 { "var c" } else { "c" };
                    blk.push_str(&format!(
                        "                    {decl} = a{k}.compare(b{k})\n                    if c != 0 {{ return c }}\n"
                    ));
                }
                blk.push_str("                    0\n                }");
                body.push_str(&format!("                case {other_pat} {blk}\n"));
            }
        }
        body.push_str("            } }\n");
    }
    body.push_str("        }\n    }\n");
    body
}

fn enum_hash_body(e: &Enum) -> String {
    let mut body = String::from("    fun hash(self) -> int {\n        return match self {\n");
    for (idx, v) in e.variants.iter().enumerate() {
        let n = variant_arity(v);
        if n == 0 {
            body.push_str(&format!(
                "            case {} {{ {} }}\n",
                v.name,
                idx * 17 + 1
            ));
        } else {
            let binds: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
            let mut acc = format!("{}", idx * 17 + 1);
            for i in 0..n {
                acc = format!("({acc}) * 31 + a{i}.hash()");
            }
            body.push_str(&format!(
                "            case {}({}) {{ {} }}\n",
                v.name,
                binds.join(", "),
                acc
            ));
        }
    }
    body.push_str("        }\n    }\n");
    body
}

/// Build a `to_string` or `debug` body for an enum. A unit variant prints
/// its name; a payload variant prints `Name(p0, p1)` using each payload's
/// `to_string`/`debug`.
fn enum_to_string_body(e: &Enum, method: &str) -> String {
    let fn_name = if method == "debug" {
        "debug"
    } else {
        "to_string"
    };
    let mut body = format!("    fun {fn_name}(self) -> str {{\n        return match self {{\n");
    for v in &e.variants {
        let n = variant_arity(v);
        if n == 0 {
            body.push_str(&format!("            case {0} {{ \"{0}\" }}\n", v.name));
        } else {
            let binds: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
            let inner = if method == "to_string" {
                "repr"
            } else {
                method
            };
            let parts: Vec<String> = (0..n).map(|i| format!("${{a{i}.{inner}()}}")).collect();
            body.push_str(&format!(
                "            case {0}({1}) {{ \"{0}({2})\" }}\n",
                v.name,
                binds.join(", "),
                parts.join(", ")
            ));
        }
    }
    body.push_str("        }\n    }\n");
    body
}

// ----- ToJson / FromJson -----
//
// The JSON encoding: a struct becomes a JSON object keyed by field name;
// an enum becomes a tagged object `{"tag": "Variant", "values": [...]}`,
// where a unit variant has an empty `values` array. Each field or payload
// slot serializes through its own type's `to_json` and decodes through its
// `from_json`, so a member type must itself implement the trait (the type
// checker reports a missing impl with its normal bound diagnostic).

/// Helper free functions the derived `from_json` bodies call by bare name.
/// They are emitted into the generated program once via [`json_helper_decls`]
/// (not the bundled `std/json`) because a bundled free function is namespaced
/// and so unreachable by its bare name from generated source. The names are
/// prefixed to avoid
/// colliding with a user declaration.
const JSON_HELPERS: &str = r#"fun raven_derive_json_decode[T: FromJson](j: raven_derive_JsonValue) -> Result[T, raven_derive_Error] {
    return T.from_json(j)
}
fun raven_derive_json_field(j: raven_derive_JsonValue, key: str) -> Result[raven_derive_JsonValue, raven_derive_Error] {
    return match j.get(key) {
        case Some(v) { Ok(v) }
        case None { Err(raven_derive_Error(kind: "json", message: "missing field ".concat(key))) }
    }
}
fun raven_derive_json_optional(j: raven_derive_JsonValue, key: str) -> Result[raven_derive_JsonValue, raven_derive_Error] {
    return match j {
        case Object(_) {
            match j.get(key) {
                case Some(v) { Ok(v) }
                case None { Ok(raven_derive_JsonValue.Null) }
            }
        }
        case _ { Err(raven_derive_Error(kind: "json", message: "expected an object")) }
    }
}
fun raven_derive_json_index(j: raven_derive_JsonValue, i: int) -> Result[raven_derive_JsonValue, raven_derive_Error] {
    return match j.at(i) {
        case Some(v) { Ok(v) }
        case None { Err(raven_derive_Error(kind: "json", message: "missing payload element")) }
    }
}
fun raven_derive_json_arity(vals: raven_derive_JsonValue, n: int) -> Result[bool, raven_derive_Error] {
    return match vals {
        case Array(items) {
            Ok(true) if items.len() == n else Err(raven_derive_Error(kind: "json", message: "wrong number of payload values for variant"))
        }
        case _ { Err(raven_derive_Error(kind: "json", message: "enum payload values is not an array")) }
    }
}
fun raven_derive_json_tag(j: raven_derive_JsonValue) -> Result[str, raven_derive_Error] {
    let t = raven_derive_json_field(j, "tag")?
    return match t {
        case Str(s) { Ok(s) }
        case _ { Err(raven_derive_Error(kind: "json", message: "enum tag is not a string")) }
    }
}
fun raven_derive_tagged(tag: str, values: list[raven_derive_JsonValue]) -> raven_derive_JsonValue {
    let m: dict[str, raven_derive_JsonValue] = Map.new()
    m.set("tag", raven_derive_JsonValue.Str(tag))
    m.set("values", raven_derive_JsonValue.Array(values))
    return raven_derive_JsonValue.Object(m)
}
fun raven_derive_tagged_unit(tag: str) -> raven_derive_JsonValue {
    let values: list[raven_derive_JsonValue] = []
    return raven_derive_tagged(tag, values)
}
"#;

/// Render a `Type` back to its source form so a derived `from_json` can
/// annotate a decoded local with the field's exact declared type (which
/// drives the `from_json_value` type parameter). Only the type shapes that
/// appear in a struct field or a tuple variant are handled; an unexpected
/// shape renders as `_` and fails the later type check rather than silently
/// miscompiling.
fn render_type(ty: &Type) -> String {
    match &ty.kind {
        TypeKind::Path(p) => render_type_path(p),
        TypeKind::Optional(inner) => format!("Option[{}]", render_type(inner)),
        TypeKind::Unit => "()".to_string(),
        TypeKind::Dyn(p) => format!("dyn {}", render_type_path(p)),
        TypeKind::Function { .. } => "_".to_string(),
    }
}

fn render_type_path(p: &TypePath) -> String {
    let segs: Vec<String> = p
        .segments
        .iter()
        .map(|s| {
            let name = match s.name.as_str() {
                "Int" => "int",
                "Float" => "float",
                "Bool" => "bool",
                "String" => "str",
                "Char" => "char",
                "List" => "list",
                "Map" => "dict",
                "Set" => "set",
                other => other,
            };
            if s.generics.is_empty() {
                name.to_string()
            } else {
                let args: Vec<String> = s.generics.iter().map(render_type).collect();
                format!("{}[{}]", name, args.join(", "))
            }
        })
        .collect();
    segs.join(".")
}

/// `to_json` for a struct: build a JSON object keyed by field name, each
/// value the field's own `to_json()`. A field-less struct is the empty
/// object.
fn struct_to_json_body(s: &Struct) -> String {
    let mut body = format!(
        "    fun to_json(self) -> raven_derive_JsonValue {{\n        let m: dict[str, raven_derive_JsonValue] = Map.with_capacity({})\n",
        s.fields.len()
    );
    for f in &s.fields {
        body.push_str(&format!(
            "        m.set(\"{0}\", self.{0}.to_json())\n",
            f.name
        ));
    }
    body.push_str("        return raven_derive_JsonValue.Object(m)\n    }\n");
    body
}

/// `from_json` for a struct: pull each field from the object by name and
/// decode it to the field's declared type, propagating a missing or wrong
/// typed field as an `Err`, then construct the struct.
fn struct_from_json_body(s: &Struct, self_ty: &str) -> String {
    let mut body = format!("    fun from_json(j: raven_derive_JsonValue) -> Result[{self_ty}, raven_derive_Error] {{\n");
    for f in &s.fields {
        // A missing key decodes an `Option` field as `None`, so a client can
        // leave optional fields out (a partial update).
        let ty = render_type(&f.ty);
        let getter = if ty.starts_with("Option[") {
            "raven_derive_json_optional"
        } else {
            "raven_derive_json_field"
        };
        body.push_str(&format!(
            "        let f_{0}: {1} = raven_derive_json_decode({2}(j, \"{0}\")?)?\n",
            f.name, ty, getter
        ));
    }
    let inits: Vec<String> = s
        .fields
        .iter()
        .map(|f| format!("{0}: f_{0}", f.name))
        .collect();
    if inits.is_empty() {
        body.push_str(&format!("        return Ok({}())\n    }}\n", s.name));
    } else {
        body.push_str(&format!(
            "        return Ok({}({}))\n    }}\n",
            s.name,
            inits.join(", ")
        ));
    }
    body
}

/// The positional payload types of a tuple variant (empty for a unit
/// variant). Struct-style variants are rejected before this is reached.
fn variant_tuple_types(v: &EnumVariant) -> &[Type] {
    match &v.payload {
        VariantPayload::Tuple(tys) => tys,
        _ => &[],
    }
}

/// `to_json` for an enum: match self and emit the tagged object
/// `{"tag": "Variant", "values": [p0, p1, ...]}`. A unit variant emits an
/// empty `values` array.
fn enum_to_json_body(e: &Enum) -> String {
    let mut body = String::from(
        "    fun to_json(self) -> raven_derive_JsonValue {\n        return match self {\n",
    );
    for v in &e.variants {
        let n = variant_arity(v);
        if n == 0 {
            body.push_str(&format!(
                "            case {0} {{ raven_derive_tagged_unit(\"{0}\") }}\n",
                v.name
            ));
        } else {
            let binds: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
            let vals: Vec<String> = (0..n).map(|i| format!("a{i}.to_json()")).collect();
            body.push_str(&format!(
                "            case {0}({1}) {{ raven_derive_tagged(\"{0}\", [{2}]) }}\n",
                v.name,
                binds.join(", "),
                vals.join(", ")
            ));
        }
    }
    body.push_str("        }\n    }\n");
    body
}

/// `from_json` for an enum: read the tag, dispatch to the matching variant,
/// decode each payload slot positionally, and error on an unknown tag.
fn enum_from_json_body(e: &Enum, self_ty: &str) -> String {
    let mut body = format!(
        "    fun from_json(j: raven_derive_JsonValue) -> Result[{self_ty}, raven_derive_Error] {{\n        let tag = raven_derive_json_tag(j)?\n        let vals = raven_derive_json_field(j, \"values\")?\n"
    );
    for v in &e.variants {
        body.push_str(&format!("        if tag.equals(\"{}\") {{\n", v.name));
        let tys = variant_tuple_types(v);
        // `values` must be an array holding exactly this variant's payload
        // arity, so a unit variant rejects any non-empty payload and a tuple
        // variant rejects too few or too many elements.
        body.push_str(&format!(
            "            let _arity = raven_derive_json_arity(vals, {})?\n",
            tys.len()
        ));
        if tys.is_empty() {
            body.push_str(&format!("            return Ok({}.{})\n", e.name, v.name));
        } else {
            for (i, ty) in tys.iter().enumerate() {
                body.push_str(&format!(
                    "            let p{0}: {1} = raven_derive_json_decode(raven_derive_json_index(vals, {0})?)?\n",
                    i,
                    render_type(ty)
                ));
            }
            let args: Vec<String> = (0..tys.len()).map(|i| format!("p{i}")).collect();
            body.push_str(&format!(
                "            return Ok({}.{}({}))\n",
                e.name,
                v.name,
                args.join(", ")
            ));
        }
        body.push_str("        }\n");
    }
    body.push_str(
        "        return Err(raven_derive_Error(kind: \"json\", message: \"unknown tag \".concat(tag)))\n    }\n",
    );
    body
}

fn derive_error(detail: String) -> RavenError {
    let span = crate::span::Span::point(
        std::sync::Arc::new(std::path::PathBuf::from("<derive>")),
        0,
        1,
        1,
    );
    RavenError::resolve(
        ResolveError::Other(format!("derive expansion failed: {detail}")),
        span,
    )
}

/// For each implicitly derived trait, the type names that implement it.
pub type TraitTable = std::collections::HashMap<String, std::collections::HashSet<String>>;

pub const IMPLICIT: [&str; 3] = ["Eq", "Hash", "ToString"];

/// Derive `Eq`, `Hash`, and `ToString` for every type whose fields support
/// them. `known` lists types declared elsewhere (the stdlib, other modules)
/// that already implement each trait.
pub fn add_implicit_derives(items: &mut [Decl], known: &TraitTable) {
    if std::env::var_os("RAVEN_EXPERIMENT_NO_IMPLICIT").is_some() {
        return;
    }
    for trait_name in IMPLICIT {
        add_implicit(items, trait_name, known);
    }
}

/// Record which types in `items` implement each implicitly derived trait,
/// through an impl or a derive request.
pub fn extend_trait_table(table: &mut TraitTable, items: &[Decl]) {
    for trait_name in IMPLICIT {
        let set = table.entry(trait_name.to_string()).or_default();
        for d in items {
            match &d.kind {
                DeclKind::Struct(s) if s.derives.iter().any(|t| t == trait_name) => {
                    set.insert(s.name.clone());
                }
                DeclKind::Enum(e) if e.derives.iter().any(|t| t == trait_name) => {
                    set.insert(e.name.clone());
                }
                DeclKind::Impl(i) => {
                    let is_trait = i
                        .trait_or_type
                        .segments
                        .last()
                        .is_some_and(|s| s.name == trait_name);
                    if let (true, Some(target)) = (is_trait, &i.for_type) {
                        if let Some(seg) = target.segments.last() {
                            set.insert(seg.name.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

// The classes behind `dict`, `set`, and tuples. Their impls are written by
// hand in the stdlib, and a generated impl could not name them anyway.
fn is_builtin_spelled(name: &str) -> bool {
    matches!(name, "Map" | "Set") || name.starts_with("Tuple")
}

fn add_implicit(items: &mut [Decl], trait_name: &str, known: &TraitTable) {
    use std::collections::{HashMap, HashSet};
    // Types declared elsewhere are looked up in `known` in place, not
    // copied: it holds every type merged so far.
    let local: HashSet<String> = items
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Struct(s) => Some(s.name.clone()),
            DeclKind::Enum(e) => Some(e.name.clone()),
            _ => None,
        })
        .collect();
    let mut has = Has {
        own: HashSet::new(),
        known: known.get(trait_name),
        local: &local,
    };
    let method = match trait_name {
        "Eq" => "equals",
        "Hash" => "hash",
        _ => "to_string",
    };
    for d in items.iter() {
        // A type that defines the trait's method itself keeps its own.
        if let DeclKind::Impl(i) = &d.kind {
            if i.for_type.is_none() && i.items.iter().any(|f| f.name == method) {
                if let Some(seg) = i.trait_or_type.segments.last() {
                    has.insert(seg.name.clone());
                }
            }
        }
        if let DeclKind::Impl(i) = &d.kind {
            let is_trait = i
                .trait_or_type
                .segments
                .last()
                .is_some_and(|s| s.name == trait_name);
            if let (true, Some(target)) = (is_trait, &i.for_type) {
                if let Some(seg) = target.segments.last() {
                    has.insert(seg.name.clone());
                }
            }
        }
    }
    let mut fields: HashMap<String, (Vec<String>, Vec<Type>)> = HashMap::new();
    for d in items.iter() {
        match &d.kind {
            DeclKind::Struct(s) => {
                if s.derives.iter().any(|t| t == trait_name) {
                    has.insert(s.name.clone());
                } else if !s.repr_c && !is_builtin_spelled(&s.name) {
                    let gens = s.generics.iter().map(|g| g.name.clone()).collect();
                    let tys = s.fields.iter().map(|f| f.ty.clone()).collect();
                    fields.insert(s.name.clone(), (gens, tys));
                }
            }
            DeclKind::Enum(e) => {
                if e.derives.iter().any(|t| t == trait_name) {
                    has.insert(e.name.clone());
                    continue;
                }
                let mut tys = Vec::new();
                let mut ok = true;
                for v in &e.variants {
                    match &v.payload {
                        VariantPayload::Unit => {}
                        VariantPayload::Tuple(ts) => tys.extend(ts.iter().cloned()),
                        VariantPayload::Struct(_) => ok = false,
                    }
                }
                if ok {
                    let gens = e.generics.iter().map(|g| g.name.clone()).collect();
                    fields.insert(e.name.clone(), (gens, tys));
                }
            }
            _ => {}
        }
    }
    fields.retain(|name, _| !has.contains(name));
    let mut eligible: HashSet<String> = fields.keys().cloned().collect();
    loop {
        let before = eligible.len();
        let snapshot = eligible.clone();
        eligible.retain(|name| {
            let (gens, tys) = &fields[name];
            tys.iter()
                .all(|t| type_supports(t, trait_name, gens, &snapshot, &has))
        });
        if eligible.len() == before {
            break;
        }
    }
    for d in items.iter_mut() {
        let added = match &mut d.kind {
            DeclKind::Struct(s) if eligible.contains(&s.name) => {
                s.derives.push(trait_name.into());
                true
            }
            DeclKind::Enum(e) if eligible.contains(&e.name) => {
                e.derives.push(trait_name.into());
                true
            }
            _ => false,
        };
        if added {
            if let Some(k) = implicit_key(&d.span, trait_name) {
                IMPLICIT_ADDED.with(|s| s.borrow_mut().insert(k));
            }
        }
    }
}

/// The types that implement a trait without deriving it here.
struct Has<'a> {
    own: std::collections::HashSet<String>,
    known: Option<&'a std::collections::HashSet<String>>,
    local: &'a std::collections::HashSet<String>,
}

impl Has<'_> {
    fn insert(&mut self, name: String) {
        self.own.insert(name);
    }

    fn contains(&self, name: &str) -> bool {
        self.own.contains(name)
            || (self.known.is_some_and(|k| k.contains(name)) && !self.local.contains(name))
    }
}

fn type_supports(
    t: &Type,
    trait_name: &str,
    gens: &[String],
    eligible: &std::collections::HashSet<String>,
    has: &Has<'_>,
) -> bool {
    match &t.kind {
        TypeKind::Optional(inner) => type_supports(inner, trait_name, gens, eligible, has),
        TypeKind::Path(p) if p.segments.len() == 1 => {
            let seg = &p.segments[0];
            let args_ok = || {
                seg.generics
                    .iter()
                    .all(|g| type_supports(g, trait_name, gens, eligible, has))
            };
            let builtin: &[&str] = match trait_name {
                "Hash" => &["Int", "Bool", "Char", "String"],
                _ => &["Int", "Float", "Bool", "Char", "String"],
            };
            let containers: &[&str] = &["List", "Option", "Result", "Map", "Set"];
            let is_tuple = |n: &str| {
                n.strip_prefix("Tuple")
                    .and_then(|k| k.parse::<usize>().ok())
                    .is_some_and(|k| (2..=6).contains(&k))
            };
            match seg.name.as_str() {
                n if builtin.contains(&n) => true,
                n if containers.contains(&n) || is_tuple(n) => args_ok(),
                n if gens.iter().any(|g| g == n) => true,
                n if eligible.contains(n) || has.contains(n) => args_ok(),
                _ => false,
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Impl;
    use std::path::PathBuf;

    fn parse_src(src: &str) -> File {
        let tokens = Lexer::new(src.to_string(), PathBuf::from("main.rv"))
            .tokenize()
            .expect("lex");
        parse(&tokens).expect("parse")
    }

    /// Collect the trait impls (`impl Trait for Type`) that `expand_derives`
    /// synthesizes for `src`.
    fn derived_impls(src: &str) -> Vec<Impl> {
        let file = parse_src(src);
        let mut out = Vec::new();
        expand_derives(&file.items, &mut out, "<derive>").expect("expand");
        out.into_iter()
            .filter_map(|d| match d.kind {
                DeclKind::Impl(i) => Some(i),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn struct_derive_generates_one_impl_per_trait() {
        let impls =
            derived_impls("@derive(Eq, Hash, ToString, Debug)\nclass Point { x: int, y: int }\n");
        let traits: Vec<String> = impls
            .iter()
            .map(|i| i.trait_or_type.segments[0].name.clone())
            .collect();
        assert_eq!(traits, vec!["Eq", "Hash", "ToString", "Debug"]);
        // Every impl targets `Point` and carries one method.
        for i in &impls {
            assert_eq!(i.for_type.as_ref().unwrap().segments[0].name, "Point");
            assert_eq!(i.items.len(), 1);
        }
    }

    #[test]
    fn generic_derive_carries_per_param_bound() {
        let impls = derived_impls("@derive(Eq)\nclass Pair[A, B] { first: A, second: B }\n");
        let eq = &impls[0];
        // The impl is generic with the derived trait as each param's bound.
        let bounds: Vec<(String, String)> = eq
            .generics
            .iter()
            .map(|g| (g.name.clone(), g.bounds[0].segments[0].name.clone()))
            .collect();
        assert_eq!(
            bounds,
            vec![
                ("A".to_string(), "Eq".to_string()),
                ("B".to_string(), "Eq".to_string())
            ]
        );
        // The self type is `Pair<A, B>`.
        let for_ty = eq.for_type.as_ref().unwrap();
        assert_eq!(for_ty.segments[0].name, "Pair");
        assert_eq!(for_ty.segments[0].generics.len(), 2);
    }

    #[test]
    fn enum_payload_derive_generates_eq_and_to_string() {
        let impls = derived_impls(
            "@derive(Eq, ToString)\nenum Shape { Dot, Circle(int), Rect(int, int) }\n",
        );
        assert_eq!(impls.len(), 2);
        for i in &impls {
            assert_eq!(i.for_type.as_ref().unwrap().segments[0].name, "Shape");
        }
    }

    #[test]
    fn no_derive_generates_nothing() {
        let impls = derived_impls("class Point { x: int }\n");
        assert!(impls.is_empty());
    }

    #[test]
    fn unsupported_trait_is_rejected() {
        let file = parse_src("@derive(Clone)\nclass Point { x: int }\n");
        let mut out = Vec::new();
        let err =
            expand_derives(&file.items, &mut out, "<derive>").expect_err("Clone is not derivable");
        assert!(format!("{err}").contains("Clone"), "got: {err}");
    }

    #[test]
    fn ord_is_derivable() {
        let impls = derived_impls("@derive(Ord)\nclass P { x: int, y: int }\n");
        let traits: Vec<String> = impls
            .iter()
            .map(|i| i.trait_or_type.segments[0].name.clone())
            .collect();
        assert!(
            traits.contains(&"Ord".to_string()),
            "expected a derived Ord impl, got: {traits:?}"
        );
    }

    #[test]
    fn named_variant_enum_derives() {
        let file = parse_src("@derive(Eq)\nenum E { V(a: int) }\n");
        let mut out = Vec::new();
        expand_derives(&file.items, &mut out, "<derive>").expect("derive");
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn json_derive_generates_to_and_from_json_impls() {
        let impls = derived_impls("@derive(ToJson, FromJson)\nclass Point { x: int, y: int }\n");
        let traits: Vec<String> = impls
            .iter()
            .map(|i| i.trait_or_type.segments[0].name.clone())
            .collect();
        assert_eq!(traits, vec!["ToJson", "FromJson"]);
        for i in &impls {
            assert_eq!(i.for_type.as_ref().unwrap().segments[0].name, "Point");
            assert_eq!(i.items.len(), 1);
        }
        let method_names: Vec<String> = impls
            .iter()
            .flat_map(|i| i.items.iter().map(|m| m.name.clone()))
            .collect();
        assert_eq!(method_names, vec!["to_json", "from_json"]);
    }

    #[test]
    fn json_derive_reports_helpers_needed_and_keeps_them_out_of_the_impls() {
        // A JSON derive reports that the shared helpers are needed, but does not
        // emit them inline: they are global, fixed-named free functions, so the
        // caller emits them once for the whole program. Emitting them per
        // derive call declared them several times in a multi-module project.
        let file = parse_src(
            "@derive(ToJson)\nclass A { x: int }\n@derive(FromJson)\nclass B { y: int }\n",
        );
        let mut out = Vec::new();
        let needs = expand_derives(&file.items, &mut out, "<derive>").expect("expand");
        assert!(needs, "a JSON derive reports the helpers are needed");
        assert!(
            !out.iter().any(|d| matches!(&d.kind, DeclKind::Function(f) if f.name.starts_with("raven_derive_json"))),
            "the helpers must not be emitted inline with the impls"
        );
    }

    #[test]
    fn json_helper_decls_declares_each_helper_once() {
        // The global helper set declares each helper exactly once, so a program
        // that emits it a single time has no duplicate declaration.
        let helpers = json_helper_decls().expect("helpers");
        let decode_count = helpers
            .iter()
            .filter(|d| matches!(&d.kind, DeclKind::Function(f) if f.name == "raven_derive_json_decode"))
            .count();
        assert_eq!(decode_count, 1, "exactly one decode helper");
        let field_count = helpers
            .iter()
            .filter(
                |d| matches!(&d.kind, DeclKind::Function(f) if f.name == "raven_derive_json_field"),
            )
            .count();
        assert_eq!(field_count, 1, "exactly one field helper");
    }

    #[test]
    fn non_json_derive_reports_no_helpers_needed() {
        let file = parse_src("@derive(Eq)\nclass Point { x: int }\n");
        let mut out = Vec::new();
        let needs = expand_derives(&file.items, &mut out, "<derive>").expect("expand");
        assert!(!needs, "no JSON helpers without a JSON derive");
        let has_helper = out.iter().any(
            |d| matches!(&d.kind, DeclKind::Function(f) if f.name.starts_with("raven_derive_json")),
        );
        assert!(!has_helper, "no JSON helper without a JSON derive");
    }

    #[test]
    fn json_derive_on_generic_carries_per_param_bound() {
        let impls = derived_impls("@derive(ToJson)\nclass Pair[A, B] { first: A, second: B }\n");
        let to_json = &impls[0];
        let bounds: Vec<(String, String)> = to_json
            .generics
            .iter()
            .map(|g| (g.name.clone(), g.bounds[0].segments[0].name.clone()))
            .collect();
        assert_eq!(
            bounds,
            vec![
                ("A".to_string(), "ToJson".to_string()),
                ("B".to_string(), "ToJson".to_string())
            ]
        );
    }

    #[test]
    fn json_derive_accepts_named_variant_enum() {
        let file = parse_src("@derive(ToJson)\nenum E { V(a: int) }\n");
        let mut out = Vec::new();
        expand_derives(&file.items, &mut out, "<derive>").expect("derive");
        assert_eq!(out.len(), 1);
    }
}
