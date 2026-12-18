//! Source spans for the Raven compiler.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// A half open byte range `[start, end)` inside a source file. `line`/`col` are
/// 1 indexed and refer to the span's start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub file: Arc<PathBuf>,
    pub start: usize,
    pub end: usize,
    pub line: u32,
    pub col: u32,
}

thread_local! {
    // Per compilation: the driver resets it, so compiling the same program
    // twice in one process gives the same generated names.
    static NEXT_COPY: std::cell::Cell<usize> = const { std::cell::Cell::new(1) };
    static DEFAULT_COPIES: std::cell::RefCell<std::collections::HashSet<usize>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Record that copy `id` is a trait default method copied into an impl.
pub fn mark_default_copy(id: usize) {
    DEFAULT_COPIES.with(|s| s.borrow_mut().insert(id));
}

/// Whether `span` is inside a trait default method copied into an impl.
pub fn in_default_copy(span: &Span) -> bool {
    let id = span.copy_id();
    id != 0 && DEFAULT_COPIES.with(|s| s.borrow().contains(&id))
}
const COPY_SHIFT: u32 = 40;

/// A fresh id for a compiler-made copy of source nodes.
/// Copy id of the `x[i] op v` value that `x[i] op= v` on a class builds. It
/// is fixed so the type checker and HIR lowering derive the same span.
/// It is the largest id that fits above `COPY_SHIFT`, which the counter
/// never hands out.
pub const COMPOUND_INDEX_COPY: usize = (1 << (usize::BITS - COPY_SHIFT)) - 1;

pub fn next_copy_id() -> usize {
    let id = NEXT_COPY.with(|c| {
        let id = c.get();
        c.set(id + 1);
        id
    });
    // Ids share a span's high bits; past this they would wrap and alias
    // other copies, so stop instead of producing wrong code.
    assert!(
        id < COMPOUND_INDEX_COPY,
        "compiler copy ids exhausted in this compilation"
    );
    id
}

/// Start copy ids from 1 again. Only the driver calls this, at the start of
/// a compilation, together with dropping the stdlib parse caches whose
/// spans carry ids from the previous one.
pub fn reset_copy_ids() {
    NEXT_COPY.with(|c| c.set(1));
    DEFAULT_COPIES.with(|s| s.borrow_mut().clear());
}

impl Span {
    /// This span as part of copy `id`. Later passes key on byte offsets, so a
    /// copied node needs offsets no other node has; the copy id replaces the
    /// high bits, which keeps nested copies distinct.
    /// The copy id this span belongs to; 0 for a span from source.
    pub fn copy_id(&self) -> usize {
        self.start >> COPY_SHIFT
    }

    /// The start offset in the source the span was copied from.
    pub fn source_start(&self) -> usize {
        self.start & ((1usize << COPY_SHIFT) - 1)
    }

    pub fn in_copy(&self, id: usize) -> Span {
        let low = (1usize << COPY_SHIFT) - 1;
        Span {
            start: (self.start & low) | (id << COPY_SHIFT),
            end: (self.end & low) | (id << COPY_SHIFT),
            ..self.clone()
        }
    }

    pub fn new(file: Arc<PathBuf>, start: usize, end: usize, line: u32, col: u32) -> Self {
        Span {
            file,
            start,
            end,
            line,
            col,
        }
    }

    /// A zero width span, used for EOF tokens and synthetic positions.
    pub fn point(file: Arc<PathBuf>, offset: usize, line: u32, col: u32) -> Self {
        Span {
            file,
            start: offset,
            end: offset,
            line,
            col,
        }
    }

    /// For a span inside a `${...}` fragment, whose file is the synthetic
    /// `path<interp:offset:index>`, the real file and the approximate byte
    /// offset in it. A nested fragment carries one marker per level, each
    /// offset relative to the enclosing fragment, so they add up. `None` for
    /// an ordinary span.
    pub fn interpolation_origin(&self) -> Option<(PathBuf, usize)> {
        let name = self.file.to_string_lossy();
        let first = name.find("<interp:")?;
        let mut base = 0usize;
        for marker in name[first..].split("<interp:").skip(1) {
            base += marker.split(':').next()?.parse::<usize>().ok()?;
        }
        let low = (1usize << COPY_SHIFT) - 1;
        Some((PathBuf::from(&name[..first]), base + (self.start & low)))
    }

    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.end == self.start
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.file.display(), self.line, self.col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> Arc<PathBuf> {
        Arc::new(PathBuf::from("test.rv"))
    }

    #[test]
    fn span_len_and_emptiness() {
        let s = Span::new(file(), 3, 7, 1, 4);
        assert_eq!(s.len(), 4);
        assert!(!s.is_empty());

        let p = Span::point(file(), 12, 2, 1);
        assert_eq!(p.len(), 0);
        assert!(p.is_empty());
    }

    #[test]
    fn span_display_formats_as_path_line_col() {
        let s = Span::new(file(), 0, 1, 5, 12);
        assert_eq!(format!("{}", s), "test.rv:5:12");
    }
}
