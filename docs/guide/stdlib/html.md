# std.html

Escaping text for HTML and reading character references back, after
Python's `html` module.

```rust
import std.html

fun main() {
    print(html.escape("<a href=\"x\">Tom & 'Jerry'</a>"))
    // &lt;a href=&quot;x&quot;&gt;Tom &amp; &#x27;Jerry&#x27;&lt;/a&gt;
    print(html.escape("<b>", quote: false)) // &lt;b&gt;
    print(html.unescape("&lt;p&gt; &#39;x&#x27; &copy;")) // <p> 'x' ©
}
```

`escape(s, quote = true)` replaces `&`, `<`, and `>`, and with `quote` also
`"` and `'`, so the result is safe in element text and in quoted attribute
values.

`unescape(s)` turns numeric references (`&#39;`, `&#x27;`) and named ones
(`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, every Latin-1 name such as
`&nbsp;`, `&copy;` and `&eacute;`, and `&trade;`, `&hellip;`, `&mdash;`,
`&ndash;`, the curly quotes, `&bull;` and `&euro;`) back into characters,
as Python's `html.unescape` does. The closing `;` is optional where HTML5
allows it: numeric references and the legacy names (`&amp`, `&lt`,
`&eacute`, `&copy`) work without it, and `&notit;` reads as `¬it;`.
`&#128;` to `&#159;` are the Windows-1252 characters (`&#128;` is `€`).
`&#0;`, a surrogate, and a number past U+10FFFF become `\u{fffd}`, while
`&#13;` is a carriage return, and the other control characters and the
noncharacters (`&#1;`, `&#65535;`) are dropped, as Python does. Other `&` text is left as it is.
