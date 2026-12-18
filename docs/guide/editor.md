# Editor setup

## Language server

`raven lsp` is a language server: it speaks the Language Server Protocol on
stdin and stdout, so any editor with an LSP client can use it. It runs the
compiler's own parser, resolver and type checker on the buffer you are editing
and gives:

- errors and warnings as you type (the same ones `raven check` prints)
- hover with the type of a variable or expression, and the signature and
  comment of a function, class, method or field
- go to definition, including into the standard library
- find references within the file, from a use or from the declaration of a
  local, parameter, function, class, field, method or variant
- rename one of those within the file; a rename that would break the file, or
  a name declared elsewhere, is refused
- signature help: the parameters of the call being written
- completion for members after `.` (fields and methods of the value's type,
  or the names of an imported module), for modules after `import std.`, for
  names after `from std.json import`, and for names in scope
- the document outline (classes, fields, methods, enums, functions)
- formatting with `raven fmt` rules, using the `[fmt]` settings of the nearest
  `rv.toml`

A file with a syntax error is still analyzed: an open quote ends at its line,
the parser skips the broken item, and the rest of the file keeps its hovers and navigation. In a package
with an `rv.lock`, `github.com/...` imports resolve from the rvpm cache, so run
`rvpm build` once after adding a dependency.

## VS Code

The Raven extension for VS Code is **Raven Language** (`martian56.raven-language`).
Install it from the Extensions view (search for "Raven Language") or from the
command line:

```bash
code --install-extension martian56.raven-language
```

It gives `.rv` files:

- syntax highlighting, including `${...}` interpolation, `c"..."` and
  `"""..."""` strings, generics and `match` arms
- snippets for common forms (`fun`, `class`, `match`, `for`, `spawn`, `main`,
  and more; type the prefix and press Tab)
- comment toggling, bracket matching and indentation
- the language server features above, started with `raven lsp`
- **Raven: Run Raven File** (Command Palette, or right-click a `.rv` file). A
  file under a package's `src/` runs the package with `rvpm run`, a `*_test.rv`
  file in a package runs `rvpm test`, and any other file runs on its own with
  `raven run <file>`
- **Raven: Restart Language Server**, after installing a new `raven`

When the language server is turned off, or the `raven` it finds is too old to
have `raven lsp`, the extension falls back to hovers and completions for
built-in functions, keywords and types.

### Settings

| Setting | Default | Meaning |
| --- | --- | --- |
| `raven.path` | `raven` | The `raven` executable for Run Raven File and the language server. Set it to a full path when `raven` is not on `PATH`. |
| `raven.languageServer.enabled` | `true` | Start `raven lsp`. Turn it off to use only highlighting, snippets and the built-in tables. |

For example, in `settings.json`:

```json
{
    "raven.path": "C:/tools/raven/raven.exe",
    "[raven]": {
        "editor.formatOnSave": true
    }
}
```

## Other editors

Point the editor's LSP client at `raven lsp` for files ending in `.rv`. For
example, in Neovim 0.11:

```lua
vim.lsp.config("raven", { cmd = { "raven", "lsp" }, filetypes = { "raven" } })
vim.filetype.add({ extension = { rv = "raven" } })
vim.lsp.enable("raven")
```

and in Helix's `languages.toml`:

```toml
[language-server.raven]
command = "raven"
args = ["lsp"]

[[language]]
name = "raven"
scope = "source.raven"
file-types = ["rv"]
roots = ["rv.toml"]
comment-token = "//"
language-servers = ["raven"]
```

The command line tools work in any editor too:

- `raven check file.rv` type-checks and reports errors and warnings
- `raven fmt --write file.rv` (or `rvpm fmt`) formats in place
- `raven run file.rv` compiles and runs

Raven's syntax is close enough to Rust's that Rust highlighting is a usable
fallback for `.rv` files when an editor has no Raven grammar.
