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

`unescape(s)` turns numeric references (`&#39;`, `&#x27;`) and the common
named ones (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&nbsp;`, `&copy;`,
`&reg;`, `&trade;`, `&hellip;`, `&mdash;`, `&ndash;`, quotes, `&euro;`,
`&times;`, and a few more) back into characters. Other `&` text is left as it
is. Unlike Python it needs the closing `;`.
