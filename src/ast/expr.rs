//! Value expressions.
//!
//! Expressions are the recursive heart of the language. Most of the
//! grammar's nesting lives here: arithmetic, calls, control flow,
//! lambdas, constructor calls.

use std::fmt;

use crate::lexer::Token;
use crate::span::Span;

use super::pattern::Pattern;
use super::stmt::Stmt;
use super::ty::Type;

/// An expression with its source span.
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

// Written out instead of derived so a very deep expression gets more stack.
impl Clone for Expr {
    fn clone(&self) -> Self {
        crate::stack::guard(|| Expr {
            kind: self.kind.clone(),
            span: self.span.clone(),
        })
    }
}

impl Drop for Expr {
    fn drop(&mut self) {
        let kind = std::mem::replace(&mut self.kind, ExprKind::Bool(false));
        crate::stack::guard(move || drop(kind));
    }
}

impl Expr {
    /// The node's kind, taken out of it. `Expr` implements `Drop`, so its
    /// fields cannot be moved out directly.
    pub fn into_kind(mut self) -> ExprKind {
        std::mem::replace(&mut self.kind, ExprKind::Bool(false))
    }

    /// A stand-in for argument `i` in a [`ExprKind::MethodChoice`] layout.
    pub fn choice_arg(i: usize, span: Span) -> Expr {
        Expr {
            kind: ExprKind::Ident {
                name: format!("\0{i}"),
                generics: Vec::new(),
            },
            span,
        }
    }

    /// The argument index this stand-in names.
    pub fn as_choice_arg(&self) -> Option<usize> {
        match &self.kind {
            ExprKind::Ident { name, .. } => name.strip_prefix('\0')?.parse().ok(),
            _ => None,
        }
    }

    /// The arguments of a method choice laid out by `layout`.
    pub fn fill_choice(layout: &[Expr], args: &[Expr]) -> Vec<Expr> {
        let value = |a: &Expr| match &a.kind {
            ExprKind::NamedArg { value, .. } => (**value).clone(),
            _ => a.clone(),
        };
        // Stand-ins sit at the top of a layout or as the items of a `*` list
        // or `**` dict; anything deeper, such as a nested call in a copied
        // default, holds its own.
        let fill = |e: &Expr| match e.as_choice_arg() {
            Some(i) => value(&args[i]),
            None => e.clone(),
        };
        layout
            .iter()
            .map(|e| match &e.kind {
                _ if e.as_choice_arg().is_some() => fill(e),
                ExprKind::Array(xs) => Expr {
                    kind: ExprKind::Array(xs.iter().map(fill).collect()),
                    span: e.span.clone(),
                },
                ExprKind::MapLit(pairs) => Expr {
                    kind: ExprKind::MapLit(
                        pairs.iter().map(|(k, v)| (k.clone(), fill(v))).collect(),
                    ),
                    span: e.span.clone(),
                },
                _ => e.clone(),
            })
            .collect()
    }

    /// This expression as a call argument.
    pub fn into_arg(self) -> Arg {
        if !matches!(self.kind, ExprKind::NamedArg { .. }) {
            return Arg::Positional(self);
        }
        let span = self.span.clone();
        match self.into_kind() {
            ExprKind::NamedArg { name, value } => Arg::Named(name, *value, span),
            _ => unreachable!(),
        }
    }
}

/// A call argument: `name: value` with the argument's span, or a plain
/// expression.
pub enum Arg {
    Named(String, Expr, Span),
    Positional(Expr),
}

impl PartialEq for Expr {
    fn eq(&self, other: &Self) -> bool {
        crate::stack::guard(|| self.kind == other.kind && self.span == other.span)
    }
}

impl std::fmt::Debug for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        crate::stack::guard(|| {
            f.debug_struct("Expr")
                .field("kind", &self.kind)
                .field("span", &self.span)
                .finish()
        })
    }
}

/// All expression node kinds.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    // ----- literals -----
    /// Integer literal.
    Int(i64),
    /// Floating point literal.
    Float(f64),
    /// Boolean literal.
    Bool(bool),
    /// Regular `"..."` string literal with no `${...}` interpolation.
    Str(String),
    /// A string literal containing one or more `${...}` interpolation
    /// segments, split into an ordered run of literal-text and embedded
    /// expression fragments. The parser produces this only when at least
    /// one real (non-escaped) `${...}` is present; otherwise the literal
    /// stays a plain `Str`. See `docs/guide/language-reference.md`.
    InterpolatedString(Vec<StrFragment>),
    /// Triple quoted block string literal. Block strings are raw and are
    /// never interpolated.
    BlockStr(String),
    /// Character literal.
    Char(char),
    /// `c"..."` FFI string.
    CStr(String),
    /// `self` keyword.
    SelfLower,
    /// `Self` keyword (the enclosing type).
    SelfUpper,

    // ----- names and aggregates -----
    /// A bare identifier, optionally with generic arguments
    /// `name<T1, T2>`.
    Ident { name: String, generics: Vec<Type> },
    /// A macro invocation `name!(...)`, `name![...]`, or `name!{...}`, kept as
    /// raw argument tokens for the formatter. Macros are expanded before the
    /// compiler parses, so this node is produced only by the formatter.
    MacroCall(MacroCall),
    /// A struct literal: `Point { x: 1, y: 2 }`. The `name` is the type
    /// path source spelling, recorded as identifier segments. Generic
    /// arguments on the path live on the leading `Ident` if any.
    StructLit {
        name: String,
        generics: Vec<Type>,
        fields: Vec<FieldInit>,
    },
    /// `[a, b, c]` array literal.
    Array(Vec<Expr>),
    /// `{a, b, c}` set literal. Always at least one element (an empty set
    /// is written `Set.new()` and a single-element `{x}` is a block). The
    /// HIR lowers this to a `Set.new()` constructor plus one `add` call
    /// per element.
    SetLit(Vec<Expr>),
    /// `{k1: v1, k2: v2}` dict literal; `{}` is the empty dict. The HIR lowers this to
    /// a `Map.new()` constructor plus one `set` call per pair.
    MapLit(Vec<(Expr, Expr)>),
    /// `(a, b, c)` tuple literal. Always at least two elements.
    Tuple(Vec<Expr>),
    /// `(expr)` parenthesized expression, retained so spans cover the
    /// parens for error reporting.
    Paren(Box<Expr>),
    /// `{ stmts...; trailing? }` block expression.
    Block(Block),

    // ----- operators -----
    /// Unary prefix operator.
    Unary { op: UnaryOp, operand: Box<Expr> },
    /// Binary infix operator.
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// `[v for p in xs if c]`, `{v for ...}`, `{k: v for ...}`, or the
    /// generator `(v for ...)`; desugared to loops. The first clause is a
    /// `for`.
    Comprehension {
        kind: CompKind,
        key: Option<Box<Expr>>,
        value: Box<Expr>,
        clauses: Vec<CompClause>,
    },
    /// `value as T`, desugared to a conversion method call.
    Cast { value: Box<Expr>, ty: super::Type },
    /// Range expression: `start..end` or `start..=end`.
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
        inclusive: bool,
    },

    // ----- calls, fields, indexing -----
    /// Function call: `callee(arg1, arg2)`.
    Call { callee: Box<Expr>, args: Vec<Expr> },
    /// `name: value` inside a call's arguments, or `..base` (name `..`).
    /// Expansion rewrites calls that carry them; none survive past it.
    NamedArg { name: String, value: Box<Expr> },
    /// `if let P = e { .. } else { .. }`; desugared after parsing.
    IfLet {
        pattern: Pattern,
        scrutinee: Box<Expr>,
        then_branch: Block,
        else_branch: Option<Box<ElseBranch>>,
    },
    /// `while let P = e { .. }`; desugared after parsing.
    WhileLet {
        pattern: Pattern,
        scrutinee: Box<Expr>,
        body: Block,
    },
    /// Method call: `receiver.name<G>(arg1, ...)`.
    MethodCall {
        receiver: Box<Expr>,
        name: String,
        generics: Vec<Type>,
        args: Vec<Expr>,
    },
    /// A method call with named or default arguments whose classes disagree
    /// on the parameters of `name`. `args` are the arguments as written;
    /// each choice lays them out for one class or trait, naming argument `i`
    /// with [`Expr::choice_arg`] placeholders. The type checker picks a
    /// layout once it knows the receiver's type, or the arguments as written
    /// when `positional` and no layout fits. Only the whole-program call
    /// expansion makes these.
    MethodChoice {
        receiver: Box<Expr>,
        name: String,
        generics: Vec<Type>,
        args: Vec<Expr>,
        choices: Vec<(String, Vec<Expr>)>,
        positional: bool,
    },
    /// Field access: `receiver.name`. No call parens.
    Field { receiver: Box<Expr>, name: String },
    /// Indexing: `receiver[index]`.
    Index {
        receiver: Box<Expr>,
        index: Box<Expr>,
    },
    /// `expr?` Result/Option propagation.
    Try(Box<Expr>),

    // ----- control flow -----
    /// `if cond { ... } else if cond { ... } else { ... }`.
    If {
        cond: Box<Expr>,
        then_branch: Block,
        /// Either another `If` expression or a final `Block`.
        else_branch: Option<Box<ElseBranch>>,
    },
    /// `match scrutinee { arms... }`.
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    /// `loop { ... }`.
    Loop(Block),
    /// `while cond { ... }`.
    While { cond: Box<Expr>, body: Block },
    /// A `for` or `while` loop with an `else` block, which runs when the
    /// loop ends without `break`; desugared after parsing.
    LoopElse {
        looped: Box<Expr>,
        else_block: Block,
    },
    /// `(name := value)`; desugared after parsing.
    Walrus { name: String, value: Box<Expr> },
    /// `a < b <= c`: each operand is evaluated once and the chain stops at
    /// the first false comparison; desugared after parsing.
    CompareChain {
        first: Box<Expr>,
        rest: Vec<(BinaryOp, Expr)>,
    },
    /// `xs[a:b:k]`, Python's slice with a step; any of `a` and `b` may be
    /// left out. Desugared after parsing.
    StepSlice {
        receiver: Box<Expr>,
        start: Option<Box<Expr>>,
        end: Option<Box<Expr>>,
        step: Box<Expr>,
    },
    /// `for pat in iter { ... }`.
    For {
        pattern: Pattern,
        iter: Box<Expr>,
        body: Block,
    },
    /// Anonymous function expression. `params_inferred` is true when the
    /// parser used the shorthand `{ x, y -> body }` form (no annotated
    /// parameter types, no return type). The full `fun(...) -> T { }`
    /// form sets it to false.
    Lambda {
        params: Vec<LambdaParam>,
        ret: Option<Type>,
        body: LambdaBody,
        params_inferred: bool,
    },
}

/// One fragment of an interpolated string literal. An interpolated
/// string is an ordered sequence of these: literal text chunks and
/// embedded expressions, in source order.
#[derive(Debug, Clone, PartialEq)]
pub enum StrFragment {
    /// A run of literal characters between embedded expressions. Already
    /// escape-decoded by the lexer (and with any `\$` un-escaped).
    Literal(String),
    /// An embedded `${expr}` expression, parsed as a normal Raven
    /// expression.
    Expr(Box<Expr>),
}

/// Unary prefix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-x` arithmetic negation.
    Neg,
    /// `!x` logical not.
    Not,
    /// `&x` reference. Semantics deferred to the type checker.
    Ref,
    /// `~x` bitwise not; `bitnot` on a class.
    BitNot,
}

/// A macro invocation, kept as raw argument tokens for the formatter.
#[derive(Debug, Clone, PartialEq)]
pub struct MacroCall {
    pub name: String,
    /// The bracket the call uses: `(`, `[`, or `{`.
    pub delim: MacroDelim,
    /// The tokens between the brackets, excluding the brackets themselves.
    pub tokens: Vec<Token>,
}

/// The bracket style of a macro invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacroDelim {
    Paren,
    Bracket,
    Brace,
}

/// Binary infix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    /// `a div b`, floor division.
    FloorDiv,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    /// `x in xs`, desugared to `xs.contains(x)`.
    In,
    /// `x not in xs`.
    NotIn,
    /// `a is b`: object identity, desugared to an address compare.
    Is,
    /// `a is not b`.
    IsNot,
    /// `**`; desugared to a `pow` call after parsing.
    Pow,
}

impl BinaryOp {
    /// The method a class defines to overload this operator.
    pub fn method_name(self) -> Option<&'static str> {
        Some(match self {
            BinaryOp::Add => "add",
            BinaryOp::Sub => "sub",
            BinaryOp::Mul => "mul",
            BinaryOp::Div => "div",
            BinaryOp::FloorDiv => "floordiv",
            BinaryOp::Mod => "mod",
            BinaryOp::Lt => "lt",
            BinaryOp::Le => "le",
            BinaryOp::Gt => "gt",
            BinaryOp::Ge => "ge",
            BinaryOp::BitOr => "bitor",
            BinaryOp::BitAnd => "bitand",
            BinaryOp::BitXor => "bitxor",
            BinaryOp::Shl => "shl",
            BinaryOp::Shr => "shr",
            _ => return None,
        })
    }

    /// The operator as it is written in source.
    ///
    /// This is the one definition of the spelling. The pretty printer, the
    /// formatter, and the type checker's diagnostics all render through it,
    /// so a new operator cannot pick up a different spelling in one of them.
    pub fn symbol(self) -> &'static str {
        match self {
            BinaryOp::In => "in",
            BinaryOp::NotIn => "not in",
            BinaryOp::Is => "is",
            BinaryOp::IsNot => "is not",
            BinaryOp::Pow => "**",
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::FloorDiv => "div",
            BinaryOp::Mod => "%",
            BinaryOp::Eq => "==",
            BinaryOp::Ne => "!=",
            BinaryOp::Lt => "<",
            BinaryOp::Le => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::Ge => ">=",
            BinaryOp::And => "and",
            BinaryOp::Or => "or",
            BinaryOp::BitAnd => "&",
            BinaryOp::BitOr => "|",
            BinaryOp::BitXor => "^",
            BinaryOp::Shl => "<<",
            BinaryOp::Shr => ">>",
        }
    }
}

impl fmt::Display for BinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.symbol())
    }
}

/// One initializer in a struct literal. Shorthand form `{ name }` is
/// represented by setting `value` to a same span `Ident` with the same
/// name (so downstream passes treat the two forms identically).
#[derive(Debug, Clone, PartialEq)]
pub struct FieldInit {
    pub name: String,
    pub value: Expr,
    pub span: Span,
}

/// A block expression: a sequence of statements with an optional trailing
/// expression. When `trailing` is `Some`, the block evaluates to that
/// expression; otherwise it evaluates to `()`.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub trailing: Option<Box<Expr>>,
    pub span: Span,
}

/// One arm in a `match` expression: `pat if guard -> body`.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
    pub span: Span,
}

/// Either an `else if ...` (recursive) or a final `else { ... }` block.
#[derive(Debug, Clone, PartialEq)]
pub enum ElseBranch {
    If(Expr),
    Block(Block),
}

/// One parameter in a lambda. For shorthand `{ x, y -> body }` lambdas
/// the `ty` is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct LambdaParam {
    pub name: String,
    pub ty: Option<Type>,
    pub span: Span,
}

/// A lambda body is either a block or a single expression after `=`.
#[derive(Debug, Clone, PartialEq)]
pub enum LambdaBody {
    Block(Block),
    Expr(Box<Expr>),
}

/// The collection a comprehension builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompKind {
    List,
    Set,
    Dict,
    /// A generator expression.
    Gen,
}

/// One `for p in xs` or `if c` clause of a comprehension.
#[derive(Debug, Clone, PartialEq)]
pub enum CompClause {
    For { pattern: Pattern, iter: Expr },
    If(Expr),
}
