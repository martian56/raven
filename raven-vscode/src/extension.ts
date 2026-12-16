import * as vscode from 'vscode';
import * as fs from 'fs';
import * as path from 'path';
import { LanguageClient, LanguageClientOptions, ServerOptions } from 'vscode-languageclient/node';

let client: LanguageClient | undefined;
// The table-driven hover and completion, used when the language server is off.
let fallback: vscode.Disposable[] = [];

const builtinDocs = new Map<string, string>([
    ['print', 'Prints its arguments separated by spaces, then a newline. Usage: `print(value)`'],
    ['println', 'Prints a `str` with a trailing newline. Usage: `from std.io import println`'],
    ['len', 'The length of a `str`, `list`, `dict`, or `set`. Usage: `len(xs)`'],
    ['range', 'The integers from `a` up to `b`, with an optional step. Usage: `range(a, b, step)`'],
    ['enumerate', 'Pairs each element with its index. Usage: `for (i, x) in enumerate(xs)`'],
    ['sorted', 'A sorted copy of a list. Usage: `sorted(xs)`'],
    ['reversed', 'A reversed copy of a list. Usage: `reversed(xs)`'],
    ['zip', 'Pairs the elements of two lists. Usage: `zip(xs, ys)`'],
    ['sum', 'The sum of a list of numbers. Usage: `sum(xs)`'],
    ['min', 'The smaller of two values, or the least element of a list. Usage: `min(a, b)`'],
    ['max', 'The larger of two values, or the greatest element of a list. Usage: `max(a, b)`'],
    ['abs', 'The absolute value of a number. Usage: `abs(x)`'],
    ['round', 'Rounds a float to the nearest integer. Usage: `round(x)`'],
    ['panic', 'Stops the program with a message. Usage: `panic("message")`'],
    ['type_name', 'Compile-time reflection: `type_name[T]()` returns the name of `T` as a `str`.'],
    ['field_names', 'Compile-time reflection: `field_names[T]()` returns a class\'s field names in declaration order.'],
    ['field_types', 'Compile-time reflection: `field_types[T]()` returns a class\'s field type names in declaration order.'],
    ['variant_names', 'Compile-time reflection: `variant_names[T]()` returns an enum\'s variant names in declaration order.'],
    ['variant_field_types', 'Compile-time reflection: `variant_field_types[T]()` returns each enum variant\'s payload type names.'],
    ['to_any', 'Runtime reflection: `to_any(value)` boxes a value into `Any`.'],
    ['type_name_of', 'Runtime reflection: `type_name_of(a: Any)` returns the runtime type name as a `str`.'],
    ['field_names_of', 'Runtime reflection: `field_names_of(a: Any)` returns the boxed value\'s field names.'],
    ['get_field', 'Runtime reflection: `get_field(a: Any, name)` reads a field by name, returning `Option[Any]`.'],
    ['set_field', 'Runtime reflection: `set_field(a: Any, name, value)` writes a field by name through an `Any`.'],
    ['cast', 'Runtime reflection: `cast[T](a: Any)` downcasts to `T`, returning `Option[T]`.'],
    ['channel', 'Concurrency (`std.sync`): `channel[T]()` creates an unbuffered `Channel[T]`. Usage: `from std.sync import channel`'],
    ['channel_buffered', 'Concurrency (`std.sync`): `channel_buffered[T](cap)` creates a buffered `Channel[T]`.'],
    ['send', 'Concurrency (`std.sync`): `ch.send(value)` sends a value, blocking until accepted.'],
    ['recv', 'Concurrency (`std.sync`): `ch.recv()` receives a value, blocking until available.'],
    ['yield_now', 'Concurrency (`std.sync`): `yield_now()` yields to the scheduler so other goroutines run.'],
    ['to_cstr', 'FFI (`std.ffi`): `to_cstr(s: str)` copies a `str` into a new `CStr`.'],
    ['from_cstr', 'FFI (`std.ffi`): `from_cstr(p: CStr)` reads a `CStr` back into a `str`.'],
    ['load', 'FFI (`std.ffi`): `load(p)` reads a `T` through a raw `CPtr[T]`.'],
    ['store', 'FFI (`std.ffi`): `store(p, value)` writes a `T` through a raw `CPtr[T]`.'],
    ['offset', 'FFI (`std.ffi`): `offset(p, count)` advances a pointer by `count` elements.'],
    ['is_null', 'FFI (`std.ffi`): `is_null(p)` reports whether a pointer is null.'],
    ['null_ptr', 'FFI (`std.ffi`): `null_ptr[T]()` returns a null `CPtr[T]`.'],
    ['alloc', 'FFI (`std.ffi`): `alloc[T](count)` allocates an unmanaged buffer; pair with `free`.'],
    ['free', 'FFI (`std.ffi`): `free(p)` frees a buffer obtained from `alloc`.'],
]);

const completionDetails = new Map<string, string>([
    ['print', 'Built-in function'],
    ['len', 'Built-in function: len(x) -> int'],
    ['range', 'Built-in function: range(a, b, step) -> list[int]'],
    ['enumerate', 'Built-in function: enumerate(xs)'],
    ['sorted', 'Built-in function: sorted(xs) -> list[T]'],
    ['reversed', 'Built-in function: reversed(xs) -> list[T]'],
    ['zip', 'Built-in function: zip(xs, ys)'],
    ['sum', 'Built-in function: sum(xs)'],
    ['min', 'Built-in function: min(a, b)'],
    ['max', 'Built-in function: max(a, b)'],
    ['abs', 'Built-in function: abs(x)'],
    ['round', 'Built-in function: round(x) -> int'],
    ['panic', 'Built-in function: panic(message)'],
    ['println', 'std.io'],
    ['type_name', 'Compile-time reflection: type_name[T]()'],
    ['field_names', 'Compile-time reflection: field_names[T]()'],
    ['field_types', 'Compile-time reflection: field_types[T]()'],
    ['variant_names', 'Compile-time reflection: variant_names[T]()'],
    ['variant_field_types', 'Compile-time reflection: variant_field_types[T]()'],
    ['to_any', 'Runtime reflection: to_any(value) -> Any'],
    ['type_name_of', 'Runtime reflection: type_name_of(a: Any) -> str'],
    ['field_names_of', 'Runtime reflection: field_names_of(a: Any)'],
    ['get_field', 'Runtime reflection: get_field(a: Any, name) -> Option[Any]'],
    ['set_field', 'Runtime reflection: set_field(a: Any, name, value)'],
    ['cast', 'Runtime reflection: cast[T](a: Any) -> Option[T]'],
    ['channel', 'Concurrency (std.sync): channel[T]() -> Channel[T]'],
    ['channel_buffered', 'Concurrency (std.sync): channel_buffered[T](cap) -> Channel[T]'],
    ['yield_now', 'Concurrency (std.sync): yield_now()'],
    ['to_cstr', 'FFI (std.ffi): to_cstr(s: str) -> CStr'],
    ['from_cstr', 'FFI (std.ffi): from_cstr(p: CStr) -> str'],
    ['load', 'FFI (std.ffi): load(p) -> T'],
    ['store', 'FFI (std.ffi): store(p, value)'],
    ['offset', 'FFI (std.ffi): offset(p, count) -> CPtr[T]'],
    ['is_null', 'FFI (std.ffi): is_null(p) -> bool'],
    ['null_ptr', 'FFI (std.ffi): null_ptr[T]() -> CPtr[T]'],
    ['alloc', 'FFI (std.ffi): alloc[T](count) -> CPtr[T]'],
    ['free', 'FFI (std.ffi): free(p)'],
]);

const keywords = [
    'let', 'var', 'fun', 'return', 'if', 'elif', 'else', 'while', 'for',
    'loop', 'in', 'break', 'continue', 'match', 'case', 'class', 'enum',
    'trait', 'impl', 'import', 'from', 'as', 'pub', 'extern', 'defer', 'dyn',
    'spawn', 'macro', 'assert', 'and', 'or', 'not', 'true', 'false', 'self', 'Self'
];

const types = [
    'int', 'float', 'bool', 'str', 'char', 'list', 'dict', 'set', 'Any',
    'Option', 'Result', 'Channel',
    'CInt', 'CLong', 'CSize', 'CStr', 'CPtr', 'CFloat', 'CDouble', 'CFnPtr'
];

export async function activate(context: vscode.ExtensionContext) {
    context.subscriptions.push(vscode.commands.registerCommand('raven.runFile', async (uri?: vscode.Uri) => {
        let file: string;
        if (uri) {
            file = uri.fsPath;
        } else {
            const editor = vscode.window.activeTextEditor;
            if (!editor || editor.document.languageId !== 'raven') {
                vscode.window.showErrorMessage('No Raven file is currently open.');
                return;
            }
            file = editor.document.fileName;
        }
        // Save first so the compiler sees the buffers, not stale disk contents.
        // A package run compiles its other modules too.
        const root = packageRoot(file);
        for (const doc of vscode.workspace.textDocuments) {
            const name = doc.uri.fsPath;
            if (doc.isDirty && doc.uri.scheme === 'file' && (name === file || (root && name.endsWith('.rv') && isInside(root, name)))) {
                await doc.save();
            }
        }
        runRavenFile(file);
    }));

    context.subscriptions.push(vscode.commands.registerCommand('raven.restartLanguageServer', async () => {
        await stopServer();
        await startServer();
    }));

    context.subscriptions.push(vscode.workspace.onDidChangeConfiguration(async event => {
        if (event.affectsConfiguration('raven.languageServer') || event.affectsConfiguration('raven.path')) {
            await stopServer();
            await startServer();
        }
    }));

    context.subscriptions.push({ dispose: () => disableFallback() });
    await startServer();
}

async function startServer() {
    const config = vscode.workspace.getConfiguration('raven');
    if (!config.get<boolean>('languageServer.enabled', true)) {
        enableFallback();
        return;
    }
    const command = config.get<string>('path') || 'raven';
    const serverOptions: ServerOptions = { command, args: ['lsp'] };
    const clientOptions: LanguageClientOptions = {
        documentSelector: [
            { scheme: 'file', language: 'raven' },
            { scheme: 'untitled', language: 'raven' },
        ],
    };
    const started = new LanguageClient('raven', 'Raven Language Server', serverOptions, clientOptions);
    try {
        await started.start();
        client = started;
        disableFallback();
    } catch (err) {
        started.dispose().catch(() => undefined);
        enableFallback();
        vscode.window.showWarningMessage(
            `Could not start the Raven language server (${command} lsp): ${err}. ` +
            'Set raven.path to a raven that has the lsp command, or turn off raven.languageServer.enabled.'
        );
    }
}

async function stopServer() {
    const running = client;
    client = undefined;
    if (running) {
        try {
            await running.stop();
        } catch {
            // Already stopped.
        }
    }
}

function disableFallback() {
    for (const d of fallback) {
        d.dispose();
    }
    fallback = [];
}

function enableFallback() {
    if (fallback.length > 0) {
        return;
    }
    fallback.push(vscode.languages.registerHoverProvider('raven', {
        provideHover(document, position) {
            const range = document.getWordRangeAtPosition(position);
            if (!range) {
                return null;
            }
            const doc = builtinDocs.get(document.getText(range));
            return doc ? new vscode.Hover(doc) : null;
        }
    }));

    fallback.push(vscode.languages.registerCompletionItemProvider('raven', {
        provideCompletionItems(document, position) {
            if (inStringOrComment(document.getText(), document.offsetAt(position))) {
                return [];
            }
            const completions: vscode.CompletionItem[] = [];
            for (const [name, detail] of completionDetails) {
                const item = new vscode.CompletionItem(name, vscode.CompletionItemKind.Function);
                item.detail = detail;
                completions.push(item);
            }
            for (const keyword of keywords) {
                const item = new vscode.CompletionItem(keyword, vscode.CompletionItemKind.Keyword);
                item.detail = 'Keyword';
                completions.push(item);
            }
            for (const type of types) {
                const item = new vscode.CompletionItem(type, vscode.CompletionItemKind.TypeParameter);
                item.detail = 'Type';
                completions.push(item);
            }
            return completions;
        }
    }));
}

// Reports whether `offset` falls inside a string literal or a comment.
function inStringOrComment(text: string, offset: number): boolean {
    let i = 0;
    while (i < offset) {
        if (text.startsWith('//', i)) {
            const end = text.indexOf('\n', i);
            if (end === -1 || end >= offset) {
                return true;
            }
            i = end + 1;
        } else if (text.startsWith('/*', i)) {
            const end = text.indexOf('*/', i + 2);
            if (end === -1 || end + 2 > offset) {
                return true;
            }
            i = end + 2;
        } else if (text.startsWith('"""', i)) {
            const end = text.indexOf('"""', i + 3);
            if (end === -1 || end + 3 > offset) {
                return true;
            }
            i = end + 3;
        } else if (text[i] === '"' || text[i] === '\'') {
            const quote = text[i];
            let j = i + 1;
            while (j < text.length && text[j] !== quote && text[j] !== '\n') {
                j += text[j] === '\\' ? 2 : 1;
            }
            if (j >= offset) {
                return true;
            }
            i = j + 1;
        } else {
            i++;
        }
    }
    return false;
}

// The nearest folder above `file` that has an rv.toml.
function packageRoot(file: string): string | undefined {
    let dir = path.dirname(file);
    while (!fs.existsSync(path.join(dir, 'rv.toml'))) {
        const parent = path.dirname(dir);
        if (parent === dir) {
            return undefined;
        }
        dir = parent;
    }
    return dir;
}

function isInside(dir: string, file: string): boolean {
    const relative = path.relative(dir, file);
    return relative !== '' && relative !== '..' && !relative.startsWith('..' + path.sep) && !path.isAbsolute(relative);
}

// The rvpm installed next to the configured raven, or the one on PATH.
function rvpmPath(raven: string): string {
    if (path.isAbsolute(raven)) {
        const sibling = path.join(path.dirname(raven), process.platform === 'win32' ? 'rvpm.exe' : 'rvpm');
        if (fs.existsSync(sibling)) {
            return sibling;
        }
    }
    return 'rvpm';
}

// `raven run` compiles one file and does not read rv.toml, so a package's own
// code goes through rvpm, which resolves its dependencies. Other files in a
// package, such as examples, are programs of their own.
function runCommand(file: string): { command: string; args: string[]; cwd: string; name: string } {
    const raven = vscode.workspace.getConfiguration('raven').get<string>('path') || 'raven';
    const root = packageRoot(file);
    if (root) {
        const rvpm = rvpmPath(raven);
        if (file.endsWith('_test.rv')) {
            return { command: rvpm, args: ['test'], cwd: root, name: `Test ${path.basename(root)}` };
        }
        if (isInside(path.join(root, 'src'), file) || path.relative(root, file) === 'lib.rv') {
            return { command: rvpm, args: ['run'], cwd: root, name: `Run ${path.basename(root)}` };
        }
    }
    return { command: raven, args: ['run', file], cwd: path.dirname(file), name: `Run ${path.basename(file)}` };
}

function runRavenFile(filePath: string) {
    const { command, args, cwd, name } = runCommand(filePath);
    // ProcessExecution starts the tool directly with no shell, so a file name
    // with shell metacharacters is passed through as a plain argument.
    const execution = new vscode.ProcessExecution(command, args, { cwd });
    const task = new vscode.Task(
        { type: 'raven-run' },
        vscode.TaskScope.Workspace,
        name,
        'raven',
        execution
    );
    task.presentationOptions = { reveal: vscode.TaskRevealKind.Always, clear: true };
    vscode.tasks.executeTask(task).then(undefined, err => {
        vscode.window.showErrorMessage(`Could not start ${command}: ${err}`);
    });
}

export function deactivate(): Thenable<void> | undefined {
    disableFallback();
    return client?.stop();
}
