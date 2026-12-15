# std.mimetypes

Guess a MIME type from a file name, path, or URL, and an extension from a
MIME type, like Python's `mimetypes`.

```rust
import std.mimetypes

fun main() {
    print(mimetypes.guess_type("photo.JPG")) // Some("image/jpeg")
    print(mimetypes.guess_type("https://x.org/site.css?v=2")) // Some("text/css")
    print(mimetypes.guess_extension("application/pdf")) // Some(".pdf")
}
```

## Functions

| Function | Returns |
|----------|---------|
| `guess_type(path) -> Option[str]` | the type for the extension of the last path segment, ignoring case, a query, and a fragment |
| `guess_type_or_default(path)` | the same, or `application/octet-stream` |
| `guess_extension(mime) -> Option[str]` | the usual extension, with its dot |
| `guess_all_extensions(mime)` | every known extension for the type |
| `add_type(mime, ext)` | add or change a mapping for this program |
| `is_text(mime)` | whether the type is text (`text/*`, JSON, XML) that should carry a charset |

The table covers web, document, image, audio, video, font, and archive
formats. `add_type` fills in anything else:

```rust
import std.mimetypes

fun main() {
    mimetypes.add_type("application/x-raven-pkg", ".rvpkg")
    print(mimetypes.guess_type("lib.rvpkg")) // Some("application/x-raven-pkg")
}
```
