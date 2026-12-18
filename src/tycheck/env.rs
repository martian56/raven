//! Declaration signature environment.
//!
//! After the declared type collection pass, every named item in the
//! file has a signature recorded in [`TypeEnv`]. The body checking pass
//! looks up signatures here when it encounters calls, field access,
//! method dispatch, and enum variant construction.

use std::collections::{HashMap, HashSet};

use crate::resolve::DeclId;
use crate::span::Span;

use super::ty::{ParamId, Ty};

/// One declared generic parameter on a signature, with its trait bounds.
#[derive(Debug, Clone)]
pub struct GenericParamSig {
    /// The parameter id (owner span plus index plus original name).
    pub id: ParamId,
    /// Names of the traits this parameter is constrained by.
    pub bounds: Vec<String>,
    /// Type arguments applied to each bound, aligned positionally with
    /// `bounds`. For a bound `T: Iterator<Int>` the entry holds `[Int]`;
    /// for a bound with no type arguments (`T: ToString`) it is empty.
    /// Resolved after all signatures are collected (see the bound-argument
    /// resolution pass in `collect`), so a method call dispatched through
    /// the bound can substitute the trait's own generic parameters with
    /// the concrete arguments rather than leaving them abstract.
    pub bound_args: Vec<Vec<Ty>>,
    pub span: Span,
}

/// A struct's declared shape: ordered field list and a name to index map.
#[derive(Debug, Clone)]
pub struct StructSig {
    pub name: String,
    pub generics: Vec<GenericParamSig>,
    pub fields: Vec<FieldSig>,
    /// `@repr(C)`: C memory layout, eligible to cross the FFI by value.
    pub repr_c: bool,
    /// The base class this class extends.
    pub base: Option<DeclId>,
    /// Methods without a body; a class with any cannot be constructed.
    pub abstract_methods: Vec<String>,
    pub span: Span,
}

impl TypeEnv {
    /// Whether class `sub` is `base` or extends it, directly or not.
    pub fn is_subclass(&self, sub: DeclId, base: DeclId) -> bool {
        let mut cur = Some(sub);
        let mut steps = 0;
        while let Some(c) = cur {
            if c == base {
                return true;
            }
            steps += 1;
            if steps > self.structs.len() {
                return false;
            }
            cur = self.structs.get(&c).and_then(|s| s.base);
        }
        false
    }

    /// The nearest class both `a` and `b` are or extend.
    pub fn common_base(&self, a: DeclId, b: DeclId) -> Option<DeclId> {
        let mut cur = Some(a);
        let mut steps = 0;
        while let Some(c) = cur {
            if self.is_subclass(b, c) {
                return Some(c);
            }
            steps += 1;
            if steps > self.structs.len() {
                return None;
            }
            cur = self.structs.get(&c).and_then(|s| s.base);
        }
        None
    }

    /// `class` and every class that extends it.
    pub fn class_and_subclasses(&self, class: DeclId) -> Vec<DeclId> {
        let mut out: Vec<DeclId> = self
            .structs
            .keys()
            .copied()
            .filter(|&id| self.is_subclass(id, class))
            .collect();
        out.sort_by_key(|d| d.0);
        out
    }
}

impl StructSig {
    /// Look up a field by name; returns `(index, type)` on success.
    pub fn field(&self, name: &str) -> Option<(usize, &Ty)> {
        self.fields
            .iter()
            .enumerate()
            .find(|(_, f)| f.name == name)
            .map(|(i, f)| (i, &f.ty))
    }
}

/// One field of a struct.
#[derive(Debug, Clone)]
pub struct FieldSig {
    pub name: String,
    pub ty: Ty,
    pub span: Span,
}

/// One enum and its variants.
#[derive(Debug, Clone)]
pub struct EnumSig {
    pub name: String,
    pub generics: Vec<GenericParamSig>,
    pub variants: Vec<VariantSig>,
    pub span: Span,
}

impl EnumSig {
    /// Look up a variant by name; returns `(index, signature)`.
    pub fn variant(&self, name: &str) -> Option<(usize, &VariantSig)> {
        self.variants
            .iter()
            .enumerate()
            .find(|(_, v)| v.name == name)
    }
}

/// One variant of an enum: optional payload.
#[derive(Debug, Clone)]
pub struct VariantSig {
    pub name: String,
    pub payload: VariantPayloadSig,
    pub span: Span,
}

/// What a variant carries.
#[derive(Debug, Clone)]
pub enum VariantPayloadSig {
    /// `Color` (no payload).
    Unit,
    /// `Pair(Int, String)` (positional types).
    Tuple(Vec<Ty>),
    /// `Person { name: String, age: Int }` (named fields).
    Struct(Vec<FieldSig>),
}

/// A function or method signature.
#[derive(Debug, Clone)]
pub struct FnSig {
    pub name: String,
    pub generics: Vec<GenericParamSig>,
    pub params: Vec<Ty>,
    pub ret: Ty,
    pub span: Span,
    /// True when this signature came from a method declaration with a
    /// `self` receiver; the parser already includes `self` in the
    /// parameter list, so this flag is purely for diagnostics.
    pub has_self: bool,
    /// True for a variadic `extern` C function (`fun printf(fmt: CStr, ...)`):
    /// extra C-FFI integer/pointer arguments may follow the fixed parameters.
    pub variadic: bool,
}

/// A trait declaration: a list of method signatures keyed by name.
#[derive(Debug, Clone)]
pub struct TraitSig {
    pub name: String,
    pub generics: Vec<GenericParamSig>,
    pub methods: HashMap<String, FnSig>,
    /// Method names in declaration order. The vtable slot order for
    /// `dyn Trait` dispatch follows this list, so the slot index of a
    /// method is its position here.
    pub method_order: Vec<String>,
    /// Every supertrait, direct or not, by name. The first is the first
    /// direct supertrait, whose methods open the vtable.
    pub supers: Vec<String>,
    /// The type arguments each entry of `supers` is applied to, in terms of
    /// this trait's parameters; `Ty::Error` where they did not resolve.
    pub super_args: Vec<Vec<Ty>>,
    pub span: Span,
}

/// One impl block: which type it implements, optionally which trait,
/// and the methods it provides.
#[derive(Debug, Clone)]
pub struct ImplSig {
    /// Generic parameters declared on the impl block itself.
    pub generics: Vec<GenericParamSig>,
    /// The implementing type. `Self` inside the block refers to this.
    pub self_ty: Ty,
    /// The trait this impl satisfies, if any. `None` for inherent impls.
    pub trait_name: Option<String>,
    /// Type arguments written on the trait in `impl Trait<A> for T`.
    pub trait_args: Vec<Ty>,
    /// Methods provided by the impl, keyed by name.
    pub methods: HashMap<String, FnSig>,
    pub span: Span,
}

/// The whole environment built by the declared type collection pass.
#[derive(Debug, Clone, Default)]
pub struct TypeEnv {
    /// Function declarations keyed by `DeclId`.
    pub functions: HashMap<DeclId, FnSig>,
    /// Struct declarations keyed by `DeclId`.
    pub structs: HashMap<DeclId, StructSig>,
    /// Enum declarations keyed by `DeclId`.
    pub enums: HashMap<DeclId, EnumSig>,
    /// Trait declarations keyed by `DeclId`.
    pub traits: HashMap<DeclId, TraitSig>,
    /// Impl blocks in declaration order.
    pub impls: Vec<ImplSig>,
    /// Top level const declarations keyed by `DeclId`.
    pub consts: HashMap<DeclId, Ty>,
    /// Top level `let` declarations keyed by `DeclId`.
    pub statics: HashMap<DeclId, Ty>,
    /// Module globals declared with `let`, which cannot be reassigned.
    pub immutable_statics: HashSet<DeclId>,
    /// A script's module variables without a written type, typed from the
    /// assignment that initializes them in the script body.
    pub script_statics: Vec<DeclId>,
    /// Extern declarations keyed by `(DeclId, item_index)`.
    pub externs: HashMap<(DeclId, usize), FnSig>,
    pub trait_impl_pairs: std::cell::OnceCell<std::rc::Rc<Vec<(String, Ty)>>>,
    pub method_index: std::cell::OnceCell<HashMap<String, Vec<usize>>>,
    /// Indexes into `impls` of the implicitly derived impls, by trait name.
    implicit_index: std::cell::OnceCell<HashMap<String, Vec<usize>>>,
    /// Implicitly derived impls (indexes into `impls`) that checked code
    /// needs. In lazy mode only these bodies are checked.
    pub implicit_demand: std::cell::RefCell<HashSet<usize>>,
    /// The implicit impls whose bodies were never checked; HIR lowering
    /// leaves them out.
    pub skipped_implicit: HashSet<SpanKey>,
    pub overloaded: std::cell::OnceCell<HashSet<String>>,
    shadowed: std::cell::OnceCell<HashSet<(usize, String)>>,
    fn_by_name: std::cell::OnceCell<HashMap<String, DeclId>>,
    impl_by_span: std::cell::OnceCell<HashMap<(usize, usize), Vec<usize>>>,
    trait_impl_index: std::cell::OnceCell<HashMap<String, Vec<usize>>>,
    equals_heads: std::cell::OnceCell<HashSet<String>>,
    subclassed: std::cell::OnceCell<HashSet<DeclId>>,
}

/// The head identity used to match a type against an `Eq` impl's self type,
/// or `None` for a type whose `==` uses a native compare instead of `equals`
/// (the primitives, and `String`, which has its own byte-equality path).
/// `Set`/`Map` are ordinary structs, so they match through the `Struct` arm.
pub(crate) fn eq_head(ty: &Ty) -> Option<&str> {
    match ty {
        Ty::Struct { name, .. } | Ty::Enum { name, .. } => Some(name),
        Ty::Option(_) => Some("Option"),
        Ty::Result(_, _) => Some("Result"),
        Ty::List(_) => Some("List"),
        _ => None,
    }
}

/// The separator in the name of a trait method that an inherent method of
/// the same name shadows (`write$$Writer`).
pub const TRAIT_METHOD_SEP: &str = "$$";

pub fn trait_method_name(method: &str, trait_name: &str) -> String {
    format!("{method}{TRAIT_METHOD_SEP}{trait_name}")
}

/// The suffix of an overload method name after `__{name}_`: an argument
/// count (`__split_0`) or the first argument's kind (`__index_on_str`).
pub fn overload_suffix(method: &str) -> Option<(&str, &str)> {
    let rest = method.strip_prefix("__")?;
    if let Some((base, tag)) = rest.rsplit_once("_on_") {
        if matches!(tag, "str" | "list" | "fun" | "item") && !base.is_empty() {
            return Some((base, tag));
        }
    }
    let (base, n) = rest.rsplit_once('_')?;
    (!base.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then_some((base, n))
}

impl TypeEnv {
    /// Record that checked code uses the impl at `idx`.
    pub fn demand_impl(&self, idx: usize) {
        if crate::resolve::derive::is_implicit_span(&self.impls[idx].span) {
            self.implicit_demand.borrow_mut().insert(idx);
        }
    }

    /// Record that checked code needs `trait_name` on `ty`, and on the types
    /// `ty` holds, from an implicitly derived impl.
    pub fn demand_trait(&self, trait_name: &str, ty: &Ty) {
        let ty = ty.strip_self();
        // A variable or parameter demands nothing; its concrete type does
        // where it is known.
        let Some(want) = shallow_head(ty) else {
            return;
        };
        if let Some(ids) = self.implicit_ids().get(trait_name) {
            for &i in ids {
                let have = shallow_head(self.impls[i].self_ty.strip_self());
                if have.is_none() || have.as_ref() == Some(&want) {
                    self.implicit_demand.borrow_mut().insert(i);
                }
            }
        }
        match ty {
            Ty::Struct { args, .. } | Ty::Enum { args, .. } => {
                for a in args {
                    self.demand_trait(trait_name, a);
                }
            }
            Ty::Option(t) | Ty::List(t) => self.demand_trait(trait_name, t),
            Ty::Result(a, b) => {
                self.demand_trait(trait_name, a);
                self.demand_trait(trait_name, b);
            }
            _ => {}
        }
    }

    fn implicit_ids(&self) -> &HashMap<String, Vec<usize>> {
        self.implicit_index.get_or_init(|| {
            let mut m: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, imp) in self.impls.iter().enumerate() {
                if let Some(t) = &imp.trait_name {
                    if crate::resolve::derive::is_implicit_span(&imp.span) {
                        m.entry(t.clone()).or_default().push(i);
                    }
                }
            }
            m
        })
    }

    /// The function declared under `name`, if any.
    pub fn function_named(&self, name: &str) -> Option<DeclId> {
        self.fn_by_name
            .get_or_init(|| {
                let mut m = HashMap::with_capacity(self.functions.len());
                for (id, sig) in &self.functions {
                    m.entry(sig.name.clone()).or_insert(*id);
                }
                m
            })
            .get(name)
            .copied()
    }

    /// The index of the impl declared at `span`.
    pub fn impl_at(&self, span: &Span) -> Option<usize> {
        self.impl_by_span
            .get_or_init(|| {
                let mut m: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
                for (i, imp) in self.impls.iter().enumerate() {
                    m.entry((imp.span.start, imp.span.end)).or_default().push(i);
                }
                m
            })
            .get(&(span.start, span.end))?
            .iter()
            .copied()
            .find(|&i| self.impls[i].span == *span)
    }

    /// Indexes into `impls` of the impls of `trait_name`, in declaration order.
    pub fn impls_of_trait(&self, trait_name: &str) -> &[usize] {
        self.trait_impl_index
            .get_or_init(|| {
                let mut m: HashMap<String, Vec<usize>> = HashMap::new();
                for (i, imp) in self.impls.iter().enumerate() {
                    if let Some(t) = &imp.trait_name {
                        m.entry(t.clone()).or_default().push(i);
                    }
                }
                m
            })
            .get(trait_name)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Whether some class extends the class `id`.
    pub fn is_subclassed(&self, id: DeclId) -> bool {
        self.subclassed
            .get_or_init(|| self.structs.values().filter_map(|s| s.base).collect())
            .contains(&id)
    }

    /// Whether an impl on a type with this [`eq_head`] defines `equals`.
    pub fn has_equals_on(&self, head: &str) -> bool {
        self.equals_heads
            .get_or_init(|| {
                self.impls_with_method("equals")
                    .iter()
                    .filter_map(|&i| eq_head(&self.impls[i].self_ty).map(str::to_string))
                    .collect()
            })
            .contains(head)
    }

    /// Indexes into `impls` of the impls that define a method `name`.
    pub fn impls_with_method(&self, name: &str) -> &[usize] {
        let index = self.method_index.get_or_init(|| {
            let mut m: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, imp) in self.impls.iter().enumerate() {
                for name in imp.methods.keys() {
                    m.entry(name.clone()).or_default().push(i);
                }
            }
            m
        });
        index.get(name).map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// Whether some impl declares an overload of method `name` (see
    /// [`overload_suffix`]).
    pub fn has_overloads(&self, name: &str) -> bool {
        self.overloaded
            .get_or_init(|| {
                let mut set = HashSet::new();
                for imp in &self.impls {
                    for m in imp.methods.keys() {
                        if let Some((base, _)) = overload_suffix(m) {
                            set.insert(base.to_string());
                        }
                    }
                }
                set
            })
            .contains(name)
    }

    /// Trait impl methods, by impl index and name, that share their name
    /// with an inherent method of the same type. They get their own symbol
    /// so the two bodies do not collide.
    fn shadowed(&self) -> &HashSet<(usize, String)> {
        self.shadowed.get_or_init(|| {
            let mut out = HashSet::new();
            let mut inherent: HashMap<&str, Vec<&Ty>> = HashMap::new();
            for imp in self.impls.iter().filter(|i| i.trait_name.is_none()) {
                for m in imp.methods.keys() {
                    inherent.entry(m).or_default().push(&imp.self_ty);
                }
            }
            for (i, imp) in self.impls.iter().enumerate() {
                if imp.trait_name.is_none() {
                    continue;
                }
                for m in imp.methods.keys() {
                    let clash = inherent
                        .get(m.as_str())
                        .is_some_and(|tys| tys.iter().any(|t| types_overlap(&imp.self_ty, t)));
                    if clash {
                        out.insert((i, m.clone()));
                    }
                }
            }
            self.trait_clashes(&mut out);
            out
        })
    }

    /// Two impls of unrelated traits on one type that both define `m`: all
    /// but one get their own symbol. The one kept is a core trait's, which
    /// the compiler calls by its plain name, or else the first.
    fn trait_clashes(&self, out: &mut HashSet<(usize, String)>) {
        // Only a method that more than one trait defines can clash; most
        // (`to_string`, `equals`, `hash`) belong to one trait across every
        // type, so this stays linear in the number of impls.
        let mut traits_of: HashMap<&str, HashSet<&str>> = HashMap::new();
        for imp in &self.impls {
            if let Some(t) = imp.trait_name.as_deref() {
                for m in imp.methods.keys() {
                    traits_of.entry(m).or_default().insert(t);
                }
            }
        }
        let shared: HashSet<&str> = traits_of
            .into_iter()
            .filter(|(_, ts)| ts.len() > 1)
            .map(|(m, _)| m)
            .collect();
        if shared.is_empty() {
            return;
        }
        // Per method, the impls by the head of their type; a generic impl
        // (`impl<T> A for T`) can meet any type.
        type Heads = HashMap<Option<(std::mem::Discriminant<Ty>, Option<DeclId>)>, Vec<usize>>;
        let head = |t: &Ty| match t.strip_self() {
            Ty::Param(_) | Ty::Var(_) | Ty::Error => None,
            t @ (Ty::Struct { id, .. } | Ty::Enum { id, .. }) => {
                Some((std::mem::discriminant(t), Some(*id)))
            }
            t => Some((std::mem::discriminant(t), None)),
        };
        let mut by_method: HashMap<&str, Heads> = HashMap::new();
        for (i, imp) in self.impls.iter().enumerate() {
            if imp.trait_name.is_none() {
                continue;
            }
            for m in imp.methods.keys().filter(|m| shared.contains(m.as_str())) {
                by_method
                    .entry(m)
                    .or_default()
                    .entry(head(&imp.self_ty))
                    .or_default()
                    .push(i);
            }
        }
        for (m, heads) in &by_method {
            let anywhere = heads.get(&None).cloned().unwrap_or_default();
            for (h, impls) in heads {
                let mut group = impls.clone();
                if h.is_some() {
                    group.extend(&anywhere);
                }
                for (k, &i) in group.iter().enumerate() {
                    for &j in &group[k + 1..] {
                        let (a, b) = (&self.impls[i], &self.impls[j]);
                        let (ta, tb) = (
                            a.trait_name.as_deref().unwrap_or_default(),
                            b.trait_name.as_deref().unwrap_or_default(),
                        );
                        if self.traits_related(ta, tb) || !types_overlap(&a.self_ty, &b.self_ty) {
                            continue;
                        }
                        let (first, second) = (i.min(j), i.max(j));
                        let (tf, ts) = (
                            self.impls[first].trait_name.as_deref().unwrap_or_default(),
                            self.impls[second].trait_name.as_deref().unwrap_or_default(),
                        );
                        let renamed = match (self.is_core_trait(tf), self.is_core_trait(ts)) {
                            (true, true) => continue,
                            (false, true) => first,
                            _ => second,
                        };
                        out.insert((renamed, m.to_string()));
                    }
                }
            }
        }
    }

    /// For a trait impl renamed because another trait's impl on the same type
    /// defines `method` too, and no inherent method does: that other trait.
    pub fn clashing_trait(&self, idx: usize, method: &str) -> Option<&str> {
        let imp = &self.impls[idx];
        let inherent = self.impls.iter().any(|o| {
            o.trait_name.is_none()
                && o.methods.contains_key(method)
                && types_overlap(&imp.self_ty, &o.self_ty)
        });
        if inherent {
            return None;
        }
        self.impls.iter().find_map(|o| {
            let t = o.trait_name.as_deref()?;
            (!self.traits_related(t, imp.trait_name.as_deref().unwrap_or_default())
                && o.methods.contains_key(method)
                && types_overlap(&imp.self_ty, &o.self_ty))
            .then_some(t)
        })
    }

    /// Whether two traits are the same or one extends the other.
    fn traits_related(&self, a: &str, b: &str) -> bool {
        let extends = |x: &str, y: &str| {
            self.traits
                .values()
                .any(|t| t.name == x && t.supers.iter().any(|s| s == y))
        };
        a == b || extends(a, b) || extends(b, a)
    }

    fn is_core_trait(&self, name: &str) -> bool {
        self.traits.values().any(|s| {
            s.name == name
                && s.span
                    .file
                    .to_string_lossy()
                    .replace('\\', "/")
                    .ends_with("std/core.rv")
        })
    }

    /// Whether any trait method is shadowed at all.
    pub fn has_shadowed(&self) -> bool {
        !self.shadowed().is_empty()
    }

    /// The name the trait impl at `idx` gives `method` after lowering:
    /// `method$$Trait` when an inherent method of the same name shadows it.
    pub fn impl_method_name(&self, idx: usize, method: &str) -> Option<String> {
        let imp = &self.impls[idx];
        let t = imp.trait_name.as_ref()?;
        self.shadowed()
            .contains(&(idx, method.to_string()))
            .then(|| trait_method_name(method, t))
    }

    /// Why the trait impl at `idx` cannot keep `method` beside an inherent
    /// one of the same name, if it cannot: the compiler calls the methods of
    /// the core traits itself, and a static function is called by type name.
    pub fn shadow_conflict(&self, idx: usize, method: &str) -> Option<String> {
        self.impl_method_name(idx, method)?;
        let imp = &self.impls[idx];
        let t = imp.trait_name.as_deref().unwrap_or_default();
        if self.is_core_trait(t) {
            return Some(format!(
                "the compiler calls `{method}` of `{t}` itself (to print, compare, hash, or iterate), so it cannot pick between the two"
            ));
        }
        let inherent_static = self.impls_with_method(method).iter().any(|&j| {
            let other = &self.impls[j];
            other.trait_name.is_none()
                && types_overlap(&imp.self_ty, &other.self_ty)
                && other.methods.get(method).is_some_and(|m| !m.has_self)
        });
        let own_static = imp.methods.get(method).is_some_and(|m| !m.has_self);
        (own_static || inherent_static).then(|| {
            format!("`Type.{method}()` could not tell which one to call, since one of them has no `self`")
        })
    }

    /// Whether some impl of `trait_name` has a shadowed `method`, so calls
    /// through the trait must name it `method$$Trait`.
    pub fn trait_method_shadowed(&self, trait_name: &str, method: &str) -> bool {
        self.shadowed()
            .iter()
            .any(|(i, m)| m == method && self.impls[*i].trait_name.as_deref() == Some(trait_name))
    }

    pub fn trait_impl_pairs(&self) -> std::rc::Rc<Vec<(String, Ty)>> {
        self.trait_impl_pairs
            .get_or_init(|| {
                std::rc::Rc::new(
                    self.impls
                        .iter()
                        .filter_map(|i| {
                            i.trait_name
                                .as_ref()
                                .map(|t| (t.clone(), i.self_ty.clone()))
                        })
                        .collect(),
                )
            })
            .clone()
    }

    /// Construct an empty environment.
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up every inherent (no trait) impl method matching `name` on
    /// `self_ty`. The vector is sorted by impl order for stable output.
    pub fn inherent_methods<'a>(&'a self, self_ty: &Ty, name: &str) -> Vec<&'a FnSig> {
        self.impls
            .iter()
            .filter(|i| i.trait_name.is_none() && tys_equal(&i.self_ty, self_ty))
            .filter_map(|i| i.methods.get(name))
            .collect()
    }

    /// Look up every trait impl method matching `name` on `self_ty`.
    /// Returns `(trait_name, signature)` pairs.
    pub fn trait_methods<'a>(&'a self, self_ty: &Ty, name: &str) -> Vec<(&'a str, &'a FnSig)> {
        self.impls
            .iter()
            .filter(|i| i.trait_name.is_some() && tys_equal(&i.self_ty, self_ty))
            .filter_map(|i| {
                i.methods
                    .get(name)
                    .map(|m| (i.trait_name.as_deref().unwrap(), m))
            })
            .collect()
    }
}

/// A span's file and byte range, used to find a declaration again.
pub type SpanKey = (std::path::PathBuf, usize, usize);

pub fn span_key(span: &Span) -> SpanKey {
    ((*span.file).clone(), span.start, span.end)
}

/// The outermost constructor of a type: the declaration for a struct or
/// enum, otherwise the kind of type. `None` for a variable or parameter,
/// which could stand for anything.
#[derive(PartialEq, Eq)]
enum ShallowHead {
    Decl(DeclId),
    Kind(std::mem::Discriminant<Ty>),
}

fn shallow_head(ty: &Ty) -> Option<ShallowHead> {
    match ty {
        Ty::Struct { id, .. } | Ty::Enum { id, .. } => Some(ShallowHead::Decl(*id)),
        Ty::Var(_) | Ty::Param(_) | Ty::Error => None,
        Ty::SelfTy(inner) => shallow_head(inner),
        other => Some(ShallowHead::Kind(std::mem::discriminant(other))),
    }
}

/// Whether some type is both an `a` and a `b`, a type parameter standing
/// for any type (the same one at each of its uses).
pub fn types_overlap(a: &Ty, b: &Ty) -> bool {
    overlap_in(a, b, &mut HashMap::new())
}

fn overlap_in(a: &Ty, b: &Ty, bound: &mut HashMap<crate::tycheck::ty::ParamId, Ty>) -> bool {
    let a = follow(a.strip_self(), bound);
    let b = follow(b.strip_self(), bound);
    let (a, b) = (a.strip_self(), b.strip_self());
    if let Ty::Param(p) = a {
        if matches!(b, Ty::Param(q) if q == p) {
            return true;
        }
        if mentions_param(p, b, bound, &mut Vec::new()) {
            return false;
        }
        bound.insert(p.clone(), b.clone());
        return true;
    }
    if let Ty::Param(_) = b {
        return overlap_in(b, a, bound);
    }
    match (a, b) {
        (Ty::Var(_) | Ty::Error, _) | (_, Ty::Var(_) | Ty::Error) => true,
        (
            Ty::Struct {
                id: x, args: xa, ..
            },
            Ty::Struct {
                id: y, args: ya, ..
            },
        )
        | (
            Ty::Enum {
                id: x, args: xa, ..
            },
            Ty::Enum {
                id: y, args: ya, ..
            },
        ) => {
            x == y
                && xa.len() == ya.len()
                && xa.iter().zip(ya).all(|(p, q)| overlap_in(p, q, bound))
        }
        (Ty::List(p), Ty::List(q))
        | (Ty::Option(p), Ty::Option(q))
        | (
            Ty::Ffi(crate::tycheck::ty::FfiTy::CPtr(p)),
            Ty::Ffi(crate::tycheck::ty::FfiTy::CPtr(q)),
        ) => overlap_in(p, q, bound),
        (Ty::Result(p1, p2), Ty::Result(q1, q2)) => {
            overlap_in(p1, q1, bound) && overlap_in(p2, q2, bound)
        }
        (
            Ty::Function {
                params: xp,
                ret: xr,
            },
            Ty::Function {
                params: yp,
                ret: yr,
            },
        ) => {
            xp.len() == yp.len()
                && xp.iter().zip(yp).all(|(p, q)| overlap_in(p, q, bound))
                && overlap_in(xr, yr, bound)
        }
        (
            Ty::Dyn {
                name: x, args: xa, ..
            },
            Ty::Dyn {
                name: y, args: ya, ..
            },
        ) => {
            x == y
                && xa.len() == ya.len()
                && xa.iter().zip(ya).all(|(p, q)| overlap_in(p, q, bound))
        }
        (x, y) => x == y,
    }
}

/// `t` with the bindings of a parameter at its top followed.
fn follow(t: &Ty, bound: &HashMap<crate::tycheck::ty::ParamId, Ty>) -> Ty {
    let mut t = t.clone();
    for _ in 0..=bound.len() {
        match &t {
            Ty::Param(p) => match bound.get(p) {
                Some(next) => t = next.strip_self().clone(),
                None => break,
            },
            _ => break,
        }
    }
    t
}

/// Whether `t`, with the bindings followed, contains parameter `p`. Each
/// bound parameter is followed once.
fn mentions_param(
    p: &crate::tycheck::ty::ParamId,
    t: &Ty,
    bound: &HashMap<crate::tycheck::ty::ParamId, Ty>,
    seen: &mut Vec<crate::tycheck::ty::ParamId>,
) -> bool {
    match t.strip_self() {
        Ty::Param(q) if q == p => true,
        Ty::Param(q) => {
            if seen.contains(q) {
                return false;
            }
            seen.push(q.clone());
            bound
                .get(q)
                .is_some_and(|b| mentions_param(p, b, bound, seen))
        }
        Ty::Struct { args, .. } | Ty::Enum { args, .. } | Ty::Dyn { args, .. } => {
            args.iter().any(|a| mentions_param(p, a, bound, seen))
        }
        Ty::List(x) | Ty::Option(x) | Ty::Ffi(crate::tycheck::ty::FfiTy::CPtr(x)) => {
            mentions_param(p, x, bound, seen)
        }
        Ty::Result(x, y) => mentions_param(p, x, bound, seen) || mentions_param(p, y, bound, seen),
        Ty::Function { params, ret } => {
            params.iter().any(|a| mentions_param(p, a, bound, seen))
                || mentions_param(p, ret, bound, seen)
        }
        _ => false,
    }
}

/// Type equality used for impl matching. The leading `SelfTy` wrapper
/// is stripped first so an `impl` written against a struct matches a
/// receiver of `SelfTy(Struct)` inside another method body.
pub fn tys_equal(a: &Ty, b: &Ty) -> bool {
    a.strip_self() == b.strip_self()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::DeclId;
    use crate::span::Span;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn span() -> Span {
        Span::new(Arc::new(PathBuf::from("t.rv")), 0, 0, 1, 1)
    }

    #[test]
    fn struct_field_lookup_returns_index() {
        let sig = StructSig {
            name: "Point".into(),
            generics: Vec::new(),
            fields: vec![
                FieldSig {
                    name: "x".into(),
                    ty: Ty::Int,
                    span: span(),
                },
                FieldSig {
                    name: "y".into(),
                    ty: Ty::Int,
                    span: span(),
                },
            ],
            repr_c: false,
            base: None,
            abstract_methods: Vec::new(),
            span: span(),
        };
        let (idx, ty) = sig.field("y").expect("y is present");
        assert_eq!(idx, 1);
        assert_eq!(ty, &Ty::Int);
        assert!(sig.field("z").is_none());
    }

    #[test]
    fn enum_variant_lookup() {
        let sig = EnumSig {
            name: "Color".into(),
            generics: Vec::new(),
            variants: vec![
                VariantSig {
                    name: "Red".into(),
                    payload: VariantPayloadSig::Unit,
                    span: span(),
                },
                VariantSig {
                    name: "Rgb".into(),
                    payload: VariantPayloadSig::Tuple(vec![Ty::Int, Ty::Int, Ty::Int]),
                    span: span(),
                },
            ],
            span: span(),
        };
        let (idx, v) = sig.variant("Rgb").expect("Rgb is present");
        assert_eq!(idx, 1);
        assert!(matches!(v.payload, VariantPayloadSig::Tuple(_)));
    }

    #[test]
    fn inherent_methods_match_self_ty() {
        let mut env = TypeEnv::new();
        let mut methods = HashMap::new();
        methods.insert(
            "get".into(),
            FnSig {
                name: "get".into(),
                generics: Vec::new(),
                params: vec![Ty::Int],
                ret: Ty::Int,
                span: span(),
                has_self: true,
                variadic: false,
            },
        );
        env.impls.push(ImplSig {
            generics: Vec::new(),
            self_ty: Ty::Struct {
                id: DeclId(0),
                name: "Point".into(),
                args: Vec::new(),
            },
            trait_name: None,
            trait_args: Vec::new(),
            methods,
            span: span(),
        });
        let found = env.inherent_methods(
            &Ty::Struct {
                id: DeclId(0),
                name: "Point".into(),
                args: Vec::new(),
            },
            "get",
        );
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn overlap_binds_each_parameter_once() {
        let owner = span();
        let t = Ty::Param(crate::tycheck::ty::ParamId::new(&owner, 0, "T"));
        let u = Ty::Param(crate::tycheck::ty::ParamId::new(&owner, 1, "U"));
        let s = |args: Vec<Ty>| Ty::Struct {
            id: DeclId(7),
            name: "S".into(),
            args,
        };
        assert!(!types_overlap(
            &s(vec![t.clone(), t.clone()]),
            &s(vec![Ty::Int, Ty::Str])
        ));
        assert!(types_overlap(
            &s(vec![t.clone(), t.clone()]),
            &s(vec![Ty::Int, Ty::Int])
        ));
        let list = |x: &Ty| Ty::List(Box::new(x.clone()));
        let a = s(vec![t.clone(), list(&t), t.clone()]);
        let b = s(vec![list(&u), u.clone(), list(&u)]);
        assert!(!types_overlap(&a, &b));
        let f = |p: Ty| Ty::Function {
            params: vec![p],
            ret: Box::new(Ty::Int),
        };
        assert!(types_overlap(&f(u.clone()), &f(Ty::Int)));
        let ptr = |x: Ty| Ty::Ffi(crate::tycheck::ty::FfiTy::CPtr(Box::new(x)));
        assert!(types_overlap(
            &s(vec![ptr(t.clone())]),
            &s(vec![ptr(Ty::Int)])
        ));
        let mut deep = Ty::Int;
        for _ in 0..100 {
            deep = list(&deep);
        }
        assert!(types_overlap(&s(vec![t.clone()]), &s(vec![deep])));
        let v = Ty::Param(crate::tycheck::ty::ParamId::new(&owner, 2, "V"));
        let w = Ty::Param(crate::tycheck::ty::ParamId::new(&owner, 3, "W"));
        assert!(types_overlap(
            &s(vec![t.clone(), u.clone(), t.clone(), u.clone()]),
            &s(vec![v.clone(), w.clone(), w.clone(), v.clone()])
        ));
        assert!(!types_overlap(
            &s(vec![t.clone(), t.clone()]),
            &s(vec![u.clone(), list(&u)])
        ));
    }
}
