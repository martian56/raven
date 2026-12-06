//! Stack growth for passes that recurse on expression nesting.

/// Run `f`, first moving to a new stack segment when this thread's stack is
/// nearly used up. Every pass that recurses once per nesting level calls
/// this, so a deep expression such as a 100,000-term sum cannot overflow.
#[inline]
pub fn guard<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(RED_ZONE, SEGMENT, f)
}

// Debug builds use tens of kilobytes per nesting level in the larger passes;
// the red zone must cover the deepest stretch between two guards.
const RED_ZONE: usize = 1024 * 1024;
const SEGMENT: usize = 32 * 1024 * 1024;
