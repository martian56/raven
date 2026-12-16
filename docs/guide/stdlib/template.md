# std.template

`Template(template: text)` is Python's `string.Template`: `$name` and
`${name}` are placeholders, and `$$` is a literal `$`. It suits text a user
edits, where `${}` interpolation does not apply. `substitute(mapping)` returns
`Err` for a placeholder missing from the dict or a `$` without a name;
`safe_substitute(mapping)` leaves those as written.

```rust
from std.template import Template

fun main() {
    let t = Template(template: "Hello $who, you owe $$\${amount}.")
    print(t.substitute({"who": "Ada", "amount": "5"}).unwrap()) // Hello Ada, you owe $5.
    print(t.safe_substitute({"who": "Bo"})) // Hello Bo, you owe $${amount}.
}
```

In a Raven string literal `${` starts interpolation, so write the template
with `\${` (or read it from a file) when it uses the braced form.
