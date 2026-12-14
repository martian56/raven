# std.csv

Reading and writing CSV, with the options of Python's `csv` module. Quoted
fields may hold the delimiter, doubled quotes, and line breaks (RFC 4180).

```rust
import std.csv

fun main() {
    let text = "name,note\nAda,\"said \"\"hi\"\", left\"\n"
    for row in csv.parse(text).unwrap() {
        print(row) // ["name", "note"], then ["Ada", "said \"hi\", left"]
    }
    for rec in csv.DictReader(text).rows().unwrap() {
        print(rec["name"], rec["note"])
    }

    let w = csv.Writer(lineterminator: "\n")
    w.writerow(["name", "note"])
    w.writerow(["Ada", "said \"hi\", left"])
    print(w.getvalue())
}
```

## Reading

| Function or class | Returns |
|---|---|
| `parse(text)`, `reader(text)` | `Result[list[list[str]], Error]`: every row as a list of fields |
| `parse_records(text)` | `Result[list[dict[str, str]], Error]`: rows keyed by the header row |
| `Reader(text).rows()` | the same as `parse` |
| `Reader(text).records()` | the same as `parse_records` |
| `DictReader(text, fieldnames: [...]).rows()` | rows keyed by `fieldnames`, or by the header row when it is empty |

All of them take the dialect options by name: `delimiter` (default `","`),
`quotechar` (default `"\""`), and `quoting`. With `quoting: csv.QUOTE_NONE`
quote characters are ordinary text. The delimiter and quote character must be
single ASCII characters, such as `";"` or `"\t"`.

A blank line reads as an empty row, as in Python; the dict readers skip it.
A short row fills the missing keys with `restval` (default `""`), and fields
past the last name are dropped. A quoted field that never closes is an
`Error` of kind `csv` that names the line it started on:

```rust
import std.csv

fun main() {
    print(csv.parse("a;b\n1;2", delimiter: ";")) // Ok([["a", "b"], ["1", "2"]])
    print(csv.parse("\"open")) // Err(csv: line 1: unterminated quoted field)
}
```

## Writing

`Writer` and `DictWriter` collect rows into a string; `getvalue()` (or
`finish()`) returns what has been written. Write it to a file with
[std.fs](fs.md).

| Method | Does |
|---|---|
| `writerow(fields)`, `write_row(fields)` | write one row |
| `writerows(rows)`, `write_rows(rows)` | write several |
| `DictWriter.writeheader()`, `write_header()` | write `fieldnames` as a row |
| `DictWriter.writerow(record)` | write a dict in `fieldnames` order; a missing key writes `restval` |

Both take `delimiter`, `quotechar`, `lineterminator` (default `"\r\n"`, as in
Python), and `quoting`:

| `quoting` | Quotes |
|---|---|
| `QUOTE_MINIMAL` (default) | fields holding the delimiter, the quote character, or a line break |
| `QUOTE_ALL` | every field |
| `QUOTE_NONNUMERIC` | every field that is not a number |
| `QUOTE_NONE` | nothing; fields are written as they are |

A quote character inside a quoted field is doubled.

```rust
import std.csv

fun main() {
    let w = csv.DictWriter(["id", "name"], lineterminator: "\n", quoting: csv.QUOTE_NONNUMERIC)
    w.writeheader()
    w.writerow({"id": "1", "name": "Ada"})
    w.writerow({"id": "2"})
    print(w.getvalue())
    // "id","name"
    // 1,"Ada"
    // 2,""
    print(csv.stringify([["a", "b,c"]], lineterminator: "\n")) // a,"b,c"
}
```

`stringify(rows)` formats a whole table at once and takes the same options.
