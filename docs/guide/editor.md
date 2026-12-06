# Editor setup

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
- hovers and completions for built-in functions, keywords and types
- **Raven: Run Raven File**, which runs `raven run <file>` in a terminal
  (Command Palette, or right-click a `.rv` file)

The extension does not type-check as you type. Run `raven check file.rv` or
`rvpm build` for the compiler's diagnostics; they print the file, line and
column, which VS Code's terminal turns into clickable links.

### Settings

| Setting | Default | Meaning |
| --- | --- | --- |
| `raven.path` | `raven` | The `raven` executable Run Raven File uses. Set it to a full path when `raven` is not on `PATH`. |

For example, in `settings.json`:

```json
{
    "raven.path": "C:/tools/raven/raven.exe"
}
```

### Format on save

The extension has no formatter of its own. To format on save, run
`raven fmt --write` from a task or a save hook, or format a whole package with
`rvpm fmt` before committing.

## Other editors

Any editor works with the command line tools:

- `raven check file.rv` type-checks and reports errors and warnings
- `raven fmt --write file.rv` (or `rvpm fmt`) formats in place
- `raven run file.rv` compiles and runs

Raven's syntax is close enough to Rust's that Rust highlighting is a usable
fallback for `.rv` files when an editor has no Raven grammar.
