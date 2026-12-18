# std.xml

Read, search, build, and write XML, after Python's `xml.etree.ElementTree`.
A document parses into a tree of `Element`s.

```rust
from std.xml import Element

fun main() {
    let feed = "<rss><channel><item id=\"1\"><title>First</title></item><item id=\"2\"><title>Second</title></item></channel></rss>"
    let root = Element.parse(feed).unwrap()
    for item in root.find_all("channel/item") {
        print(item.attr("id").unwrap(), item.find_text("title").unwrap_or("")) // 1 First, then 2 Second
    }
}
```

## Parsing

`xml.parse(text)` and `Element.parse(text)` return the root element or an
error naming the problem and its byte offset. Entity references (`&amp;`,
`&#233;`) are decoded, CDATA becomes text, and comments, processing
instructions, and the DOCTYPE are skipped. External entities are never
loaded. Namespace prefixes stay part of tag and attribute names
(`atom:link`).

Like ElementTree, the parser rejects a document that is not well formed: a
duplicate attribute, an entity other than the five XML ones (`&lt;`, `&gt;`,
`&amp;`, `&quot;`, `&apos;`), a character reference to a character XML does
not allow (`&#0;`, a surrogate), a raw `<` in an attribute value, or a name
starting with a digit, `-` or `.`. Elements may nest 256 deep; a deeper
document is an error rather than a stack overflow.

## Element

| Field | Holds |
|-------|-------|
| `tag` | the element name |
| `attrs` | a `dict[str, str]` of attributes |
| `children` | the child elements |
| `text` | the text before the first child |
| `tail` | the text after this element's end tag, up to the next sibling |

| Method | Returns |
|--------|---------|
| `attr(name) -> Option[str]`, `get(name, default = "")` | an attribute |
| `set(name, value)` | sets an attribute, returns the element |
| `add(tag, text = "")` | a new child, added last and returned |
| `append(child)`, `remove(child)` | adds or removes a child |
| `find(path) -> Option[Element]` | the first match of `path` |
| `find_all(path)` | every match, in document order |
| `find_text(path) -> Option[str]` | the text of the first match |
| `walk(tag = "")` | this element and its descendants, optionally only `tag` |
| `text_content()` | all text inside, children included |
| `to_string()`, `to_pretty(indent = "  ")` | the element as XML |

`len(e)`, `e[i]`, and `for child in e` work on the children.

## Paths

A path is steps separated by `/`. A step is a tag name, `*` for any tag, or
`.` for the current element. `//` searches all descendants instead of
direct children. A step can end in `[@name]` (has the attribute) or
`[@name='value']`.

```rust
from std.xml import Element

fun main() {
    let root = Element.parse("<html><head><link rel=\"icon\" href=\"a.png\"/><link rel=\"alternate\" href=\"feed.xml\"/></head></html>").unwrap()
    print(root.find(".//link[@rel='alternate']").unwrap().get("href")) // feed.xml
    print(len(root.find_all("head/*"))) // 2
}
```

## Building and writing

```rust
import std.xml

fun main() {
    let note = xml.element("note").set("lang", "en")
    note.add("to", "Ada")
    note.add("body", "x < y")
    print(note.to_string()) // <note lang="en"><to>Ada</to><body>x &lt; y</body></note>
    print(xml.to_document(note).starts_with("<?xml")) // true
}
```

Text and attribute values are escaped on output. `to_pretty` puts each child
on its own line; an element that holds text keeps it inline.
