# std.builtins

The helpers that Python's builtins lower to when they have no plain method
form: `any`, `all`, `divmod`, `pow(a, b, m)`, `ord`, `chr`, `input`, `zip`
over three lists, `bool(x)`, `round(x, n)`, `set(xs)`, `dict(pairs)`,
`enumerate(xs, start)`, and `sorted` or `sort` with both `key:` and
`reverse: true`. It also holds the Python method forms of `str`, `list`,
`dict`, and `set` (`s.split()`, `s.strip(chars)`, `template.format(...)`,
`xs.pop(i)`, `d.get(k, default)`, `a.issubset(b)`, and the rest listed on the
[std.string](string.md#python-names-and-signatures) and
[std.collections](collections.md#python-names-and-signatures) pages).

You never import it. The compiler merges it into a program only when the
program calls one of those builtins or methods, so programs that use none of them do
not pay to compile it. Call the builtins themselves; the names inside the
module are internal. The [std.core page](core.md#builtin-functions) lists
every builtin and its forms.
