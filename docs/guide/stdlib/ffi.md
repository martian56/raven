# std.ffi

Bridges for the C foreign-function interface. `std.ffi` converts a Raven
`str` to and from a C `CStr`, and gives you a raw pointer API over
`CPtr[T]` for allocating, reading, and writing C memory. Use it alongside an
`extern "C"` block to call C functions with runtime values.

```rust
from std.ffi import to_cstr, from_cstr

extern "C" {
    fun strlen(s: CStr) -> CSize
}

fun main() {
    let s = "hello"
    print(strlen(to_cstr(s))) // 5
}
```

The C type set (`CInt`, `CLong`, `CSize`, `CStr`, `CPtr[T]`, `CFloat`,
`CDouble`) is built into the type checker. A `c"..."` literal already yields a
`CStr` at compile time; `to_cstr` covers the case of a `str` value computed
at runtime, which has no compile-time form.

## Importing

Bring in just the helpers you use:

```rust
from std.ffi import to_cstr, from_cstr
from std.ffi import alloc, free, load, store, offset, is_null, null_ptr
from std.ffi import keep, release
```

## Memory lives outside the GC

Read this before using `to_cstr` or `alloc`.

Both `to_cstr` and `alloc` hand back memory that the garbage collector does
**not** trace and will **never** reclaim. The lifetime is manual:

- `alloc[T](...)` memory is yours to `free`. You **must** call `free` on it, or
  it leaks for the rest of the program run.
- `to_cstr(...)` copies into a fresh buffer. Release it with `free_cstr` when
  the C side is done with it, or leave it for the rest of the run. A call that
  is not freed leaks one buffer, so free each one or hoist the conversion out
  of hot loops.

The raw pointer access is unchecked, exactly like C. There are no bounds
checks and no use-after-free protection. An out-of-range `offset`, or a
`load`/`store` through a null or freed pointer, is undefined behavior. Use
`is_null` to guard a pointer a C API may return null, and keep the pointee
type `T` consistent with how the C side allocated the memory.

## String bridges

### `to_cstr(s: str) -> CStr`

Copy `s` into a fresh, null-terminated C string and return a `CStr` pointing
at the first byte. The result is a standalone copy (not the `str`'s own
length-prefixed buffer), so it is a valid `const char *` that a C function may
read or retain after the call returns. Embedded NUL bytes are kept up to the
first one, at which a C reader stops.

### `free_cstr(p: CStr)`

Release a buffer returned by `to_cstr`. A null pointer is a no-op, and the
pointer must not be used after the call. Pass only a `to_cstr` result, not a
`c"..."` literal (which is static) or a `CStr` from `from_cstr`'s source or
another C function, which have a different owner.

### `from_cstr(p: CStr) -> str`

Read the null-terminated bytes at `p`, stopping at the first NUL, and build an
ordinary GC-managed Raven `str` (the terminator is dropped). The resulting
`str` is traced and reclaimed like any other.

```rust
from std.ffi import to_cstr, from_cstr

fun main() {
    print(from_cstr(to_cstr("roundtrip"))) // roundtrip
}
```

Plain UTF-8 text without interior NUL bytes round-trips exactly. A `str`
with an embedded NUL truncates at that NUL on a round trip, since the C reader
stops there.

## Raw pointer and buffer access

`CPtr[T]` is a usable raw pointer. The following generic functions allocate,
release, and read or write C memory through it. The pointee type `T` must be a
C scalar (`CInt`, `CLong`, `CSize`, `CFloat`, `CDouble`, `CStr`) or a native
`int`/`float`; its width drives the load/store size and the element stride for
`offset`.

### `alloc[T](count: int) -> CPtr[T]`

Reserve room for `count` elements of type `T` and return a `CPtr[T]` to the
buffer. The memory is uninitialized. Returns the null pointer on a zero count
or allocation failure. The caller must `free` it.

### `free[T](p: CPtr[T])`

Release a buffer obtained from `alloc`. A null pointer is a no-op.

### `load[T](p: CPtr[T]) -> T`

Read the element of type `T` at `p`.

### `store[T](p: CPtr[T], value: T)`

Write `value` to the element of type `T` at `p`.

### `offset[T](p: CPtr[T], count: int) -> CPtr[T]`

Advance `p` by `count` elements, scaled by the size of `T`
(`p + count * sizeof(T)`). There is no indexed load in this release; compose
`load(offset(p, i))` to read element `i`.

### `is_null[T](p: CPtr[T]) -> bool`

True exactly when `p` is the null pointer. Many C APIs return null on failure,
so check before dereferencing.

### `null_ptr[T]() -> CPtr[T]`

The null `CPtr[T]`.

### Example: a buffer of `CInt`

```rust
from std.ffi import alloc, free, load, store, offset, is_null, null_ptr

fun main() {
    let n = 3
    let buf = alloc[CInt](n)
    if is_null[CInt](buf) {
        return
    }

    // Store 10, 20, 30 at successive offsets.
    store[CInt](buf, 10)
    store[CInt](offset[CInt](buf, 1), 20)
    store[CInt](offset[CInt](buf, 2), 30)

    // Read them back.
    print(load[CInt](buf)) // 10
    print(load[CInt](offset[CInt](buf, 1))) // 20
    print(load[CInt](offset[CInt](buf, 2))) // 30

    print(is_null[CInt](null_ptr[CInt]())) // true
    print(is_null[CInt](buf)) // false

    free[CInt](buf)
}
```

## Callbacks C keeps

A closure passed to C as a callback lives as long as Raven code refers to it.
That covers a C function that calls the callback before it returns. A C
library that stores the callback and calls it later (an event loop, a signal
handler, a GUI toolkit) needs the closure kept alive after the Raven caller
returns: pass it to `keep` when handing it over and to `release` when C is
done with it.

### `keep[T](value: T)`

Pin `value` as a garbage collection root. A value that is not a heap object
(an `int`, a `bool`) is left alone. Calls nest: a value kept twice needs two
`release` calls.

### `release[T](value: T)`

Undo one `keep`. Releasing a value that is not kept does nothing.

```rust
from std.ffi import keep, release

extern "C" {
    fun raven_ffi_store_cb(cb: CFnPtr, data: CPtr[Unit])
    fun raven_ffi_call_stored(x: CLong) -> CLong
}

fun install(base: CLong) -> fun(CLong) -> CLong {
    let handler = (x: CLong) -> CLong => x + base
    keep(handler)
    raven_ffi_store_cb(handler, handler)
    return handler
}

fun main() {
    let handler = install(100)
    print(raven_ffi_call_stored(5)) // 105
    release(handler)
}
```

## Calling a C function with a runtime String

Declare the C function in an `extern "C"` block, then pass a `to_cstr`
conversion of a runtime `str` where the signature expects a `CStr`:

```rust
from std.ffi import to_cstr, from_cstr

extern "C" {
    fun strlen(s: CStr) -> CSize
    fun strcmp(a: CStr, b: CStr) -> CInt
}

fun main() {
    let s = "hello"
    print(strlen(to_cstr(s))) // 5
    print(strcmp(to_cstr("abc"), to_cstr("abc"))) // 0
    print(strcmp(to_cstr("abc"), to_cstr("abd"))) // -1
}
```

The integer FFI types print directly: `CInt`, `CLong`, and `CSize` satisfy
`ToString` by widening to `int`, so a `CSize` or `CInt` result can be printed
or interpolated into a `"${...}"` string.

## See also

- The [language reference](../language-reference.md) for the FFI section:
  `extern "C"` blocks, the C type set, `c"..."` literals, `@repr(C)` classes by
  value, and `CFnPtr` callbacks.
- [std.string](string.md) for working with the `str` values you convert.
