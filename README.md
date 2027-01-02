# NEXA

NEXA is a small, statically checked language that compiles directly to native
executables. The compiler is written in Rust and emits GNU as Intel-syntax
assembly; there is no interpreter or bytecode VM in the execution path.
Current release: **v2.0.0**. Targets: x86-64 Linux, ARM Linux,
Windows x86-64, Intel Mac, and Apple Silicon Mac.

The build and package tool is called **ilico** (Latin for "on the
spot, immediately"). Since v2.0.0 it is the only command; the old
`nexa` command was removed, not kept as an alias.

[Official site](https://nexa-new-language.github.io/) ·
[Playground](https://nexa-new-language.github.io/playground.html) ·
[Discussions](https://github.com/NEXA-New-Language/nexa/discussions) ·
[Roadmap](https://github.com/orgs/NEXA-New-Language/projects/1) ·
[Good first issues](https://github.com/NEXA-New-Language/nexa/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22)

## What's new in v2.0.0

- **The tool has a name: ilico.** NEXA's build and package tool is
  `ilico` — `ilico new`, `ilico run`, `ilico add`, `ilico search`.
  The language is still NEXA and files are still `.nexa`, but the
  old `nexa` command is gone: keeping it would have kept the name
  collisions that caused the rename, and compatibility names only
  accumulate difficulty. Project files are `ilico.toml` /
  `ilico.lock`; an old project needs only those two renames, and
  ilico stops with that instruction when it finds `nexa.toml`.
  Release archives are `ilico-<version>-<target>.*` and contain
  only the `ilico` binary. Tool environment variables are now
  `ILICO_CACHE_DIR`, `ILICO_OFFLINE`, and `ILICO_INDEX_URL`, and
  the package cache lives under `~/.cache/ilico/`.

## What's new in v1.9.1

- **Checkbox labels:** `Checkbox("Agree", checked)` shows the given
  label (any String expression) instead of the bound variable's name.
  The one-argument `Checkbox(checked)` form is unchanged and still
  shows the variable name.

## What's new in v1.9.0

- **Faster function calls:** action calls no longer zero the whole
  frame, only the heap slots that need it. Measured on x86-64 Linux
  against v1.8.0: a 60,000-transaction ledger aggregation went
  97 ms → 17 ms (5.7x), the same program with 8 packages imported
  306 ms → 17 ms (17.9x), and a game update loop (500 objects x
  300 frames) 2012 ms → 250 ms (8.1x). Loop- and string-bound
  work (CSV parsing, list search, prime counting) is unchanged.
- **Monorepo packages:** git and index dependencies can name a
  folder inside the repository (`subdir = "packages/csv"`). The 18
  official pure-NEXA packages now live in one repository,
  [nexa-packages](https://github.com/NEXA-New-Language/nexa-packages);
  `ilico add csv` keeps working the same way, and existing projects
  pinned to the old per-package repositories keep resolving.
- **Release hardening (since v1.8.0):** SBOM, build attestations,
  and Immutable Releases on every release.

```nexa
enum Shape {
    Point
    Circle(Float)
}

match Shape.Circle(2.0) {
    Point { print("point") }
    Circle(r) { print(r) }   // 2.0
}

for word in split("a,b,c", ",") {
    print(word)
}
print(parse_int("123") + 1)  // 124
```

Earlier releases: v1.7.0 added the package system (git dependencies
plus a curated index, `ilico add` / `ilico search`), empty-array
inference, datetime / JSON builtins, and HTTP builtins with headers.
Full history: https://nexa-new-language.github.io/changelog.html

## Requirements

- Rust 1.85 or newer (the dependency graph uses edition 2024).
- A C toolchain (`cc`, assembler, linker) and libc/libm development files.
- Linux x86-64 to run the compiler from source. Prebuilt compilers are
  published for all five targets; generated binaries can target ARM
  Linux, Windows x86-64, Intel Mac, and Apple Silicon Mac (see the
  target sections below); cross-linking needs the matching toolchain.

## Installation

**Prebuilt binary (recommended, Linux x86-64):**

```sh
./install.sh
```

Downloads the latest release from
[GitHub Releases](https://github.com/NEXA-New-Language/nexa/releases),
verifies its SHA-256 checksum, and installs `ilico` into `~/.cargo/bin`.
An existing old `nexa` binary is left in place; the installer only
notes that it is no longer used.
If no prebuilt binary is available yet, it builds from source
automatically. `./install.sh --from-source` always builds from source.
Prebuilt binaries for the other targets (ARM Linux, Windows x86-64,
Intel Mac, Apple Silicon Mac) are on the Releases page; `install.sh`
currently only downloads the Linux x86-64 one. Pin a version with
`ILICO_VERSION=2.0.0 ./install.sh`.

**From source:**

```sh
cargo install --git https://github.com/NEXA-New-Language/nexa --locked ilico
```

(The package is named `ilico`; the library crate keeps the
language name `nexa`.) Requires cargo and `cc`. Verify with `ilico --version`. The release
profile (`opt-level = 3`, LTO, stripped) keeps the installed compiler
around 1.2 MB.

## Releasing a new version

Push a version tag and the release workflow builds and publishes the
prebuilt binary:

```sh
git tag v2.0.0
git push origin v2.0.0
```

`.github/workflows/release.yml` builds the release compiler, runs the
full test suite, and uploads the prebuilt binaries for all five targets
to the GitHub Release for that tag:
`ilico-<version>-x86_64-linux.tar.gz`,
`ilico-<version>-aarch64-linux.tar.gz`,
`ilico-<version>-x86_64-windows.zip`,
`ilico-<version>-x86_64-macos.tar.gz`, and
`ilico-<version>-aarch64-macos.tar.gz` (each plus its `.sha256`).
Each archive contains only the `ilico` binary (plus LICENSE,
README, and examples). The SBOM asset is `ilico-sbom.spdx.json`.

## Build the compiler

```sh
cargo build
cargo test --all-targets
```

## CLI

```sh
ilico new my_app
cd my_app
ilico check
ilico lint
ilico build
ilico build --release
ilico build --target aarch64-apple-darwin
ilico build --verbose   # show everything the build does, stage by stage
ilico run
ilico test
ilico add math
ilico search math
ilico add --git https://github.com/user/lib --tag v0.1.0
ilico add helper --path ../helper
ilico remove helper
ilico update
ilico clean
ilico --version
```

You can also compile and run a single file:

```sh
ilico run example.nexa
ilico example.nexa
```

Project metadata lives in `ilico.toml`; resolved package state lives in
`ilico.lock`. Build output is written under the configured `build` directory.

## Implemented language surface

The native backend supports the existing NEXA grammar:

- `let`, `var`, and `const` bindings.
- Assignment to mutable variables.
- Integer, floating-point, string, and boolean literals.
- Arithmetic: `+`, `-`, `*`, `/`, `%`.
- Comparisons: `==`, `!=`, `<`, `<=`, `>`, `>=`.
- Boolean logic: `and`, `or`, `not` (the lexer also accepts `&&`, `||`, `!`).
- String concatenation with `+` and content-based string equality.
- `if` / `else` / `else if`.
- `while` loops, with `break` / `continue` in any loop.
- `repeat <integer-expression> { ... }` loops.
- `for item in items { ... }` loops over an array, with an optional
  index: `for item, i in items { ... }`.
- Top-level `action name(params) { ... }` declarations and calls.
- Built-in `print(value)` for integers, floats, strings, and booleans.
- Built-in `assert(condition)`; a failed assertion prints
  `assertion failed` to stderr and exits with status 1. The argument
  must be a `Bool`, and the name `assert` is reserved.
- Line comments with `//`.
- Newline-separated statements; semicolons are forbidden.

Example:

```nexa
let name = "NEXA"
var score = 100

action greet(target) {
    print("Hello " + target)
}

if score >= 100 {
    greet(name)
} else {
    print("Keep going")
}

repeat 3 {
    print(score)
    score = score - 1
}
```

## Type checking and actions

Semantic analysis enforces lexical scoping, immutable/mutable binding rules,
matching operand types, boolean conditions, integer repeat counts, action arity,
and action argument types. Because the current grammar has no parameter
type annotations, action parameter types are inferred monomorphically from
their uses and call sites; conflicting uses are rejected. Unconstrained
parameters default to `String`.

## Overloading

Several actions may share one name, told apart by their inferred parameter
types. A call resolves to the most specific overload compatible with its
argument types (a parameter already pinned to the argument's type beats an
unpinned one); a call matching no overload, or two overloads equally well,
is an error. This is the answer to the monomorphic trap: one definition
cannot take two types, but two definitions can.

```nexa
action log(msg) {
    print(msg)
}
action log(n) {
    print(n + 1)
}

log("hello")  // the String overload
log(41)       // the Int overload
```

A UI program may contain action declarations alongside the app, so its
event handlers can call overloaded helpers.

## Return values

An action can hand a value back with `return`, and the value can be bound
or used in an expression. The return type is inferred from the `return`
statements (every valued return in one action must agree, and a valued
action must return on every path); a bare `return` exits a void action
early. Returning a void value is an error, and a valued `return` inside a
UI handler is an error (a bare `return` is allowed there).

```nexa
action add(a, b) {
    return a + b
}

action fib(n) {
    if n < 2 {
        return n
    }
    return fib(n - 1) + fib(n - 2)
}

let x = add(10, 20)  // 30
print(fib(10))        // 55
```

## Memory freeing

Strings, structs, and arrays are reference counted. Every string carries a 24-byte header
(len, capacity, reference count) before its data; a count of 0 means
the string is immortal (a literal). A fresh string starts at 1. Copying
a string variable, or passing one as an action argument, retains it;
reassigning a variable, returning from an action, or finishing a
temporary (a concatenation printed or compared and then discarded)
releases it, and the buffer is freed when the count reaches 0. A
long-running program that rewrites a string in a loop therefore keeps
a bounded amount of memory instead of leaking one buffer per rewrite.

## Register allocation

The first few variables of each kind live in registers instead of the
stack frame. Integer, boolean, struct and array variables use the
callee-saved registers r12–r15 (a function saves the ones it uses on
entry and restores them on exit, so a caller keeps its values across a
call); float variables use xmm6–xmm9, which are caller-saved, so they
are spilled to their home slots around calls. String variables stay on
the stack because `__nexa_str_append` takes their address, and UI state
stays in the global state array. A variable past the fourth of its kind
spills to the stack and still computes correctly. The self-assign
peepholes operate on the register directly (`add r12, 1`,
`addsd xmm6, [rip + 0.5]`), so a float loop that took 65 ms now takes
about 12 ms — the same as C++ and Rust on the same loop.

## AArch64 (ARM Linux)

NEXA also targets 64-bit ARM Linux (Raspberry Pi, ARM servers) through a
second native backend, `src/codegen/aarch64.rs`. It is a direct port of the
x86-64 code generator: values in `x0` / `d0`, the first four integer
variables in callee-saved `x19`–`x22`, the first four float variables in
callee-saved `d8`–`d11`, and the same string/array/struct heap layouts, so
programs behave identically on both targets. The constant-divisor strength
reduction is not ported yet (ARM always calls the `__nexa_div` /
`__nexa_mod` helpers), and UI programs are supported on AArch64 since
PR #17 (headless UI tests pass under QEMU).

Select the target with `ilico build --target aarch64-unknown-linux-gnu`
(or the library API). Linking uses the cross-compiler in
`ILICO_AARCH64_CC` (default `aarch64-linux-gnu-gcc`) with
`--sysroot=$ILICO_AARCH64_SYSROOT` when that variable is set. The
`tests/aarch64_test.rs` suite builds small programs and runs them under
`qemu-aarch64-static` when the toolchain is present, and passes vacuously
otherwise.

## Windows x86-64

NEXA also targets 64-bit Windows through a third native backend,
`src/codegen/win64.rs`, a port of the x86-64 code generator to the
Windows calling convention: integer arguments in rcx, rdx, r8, r9, float
arguments in xmm0–xmm3, a 32-byte shadow space below the return address,
and the same string/array/struct heap layouts, so programs behave
identically on Linux and Windows. The first four float variables live in
xmm6–xmm9, which are callee-saved on Windows (unlike Linux), so they are
never spilled around calls. The runtime helpers call the MinGW CRT
instead of raw syscalls. UI programs target Windows x86-64 too, but real Windows windows are not yet verified — UI is
headless-verified only so far.

Select the target with `ilico build --target x86_64-pc-windows-gnu`
(or the library API). Linking uses the cross-compiler in
`ILICO_WIN64_CC` (default `x86_64-w64-mingw32-gcc-posix`). The
`tests/win64_test.rs` suite builds small programs and runs them under
Wine when the toolchain is present, and passes vacuously otherwise.
## macOS (Intel, x86-64)

NEXA also targets Intel Macs through a fourth native backend,
`src/codegen/macos.rs`. The calling convention is the same System V as
Linux x86-64, so argument passing, register allocation, and most of the
code generation are identical; what changes is the output format: Mach-O
sections (`__TEXT,__text`, `__TEXT,__const`, `__DATA,__data`) instead of
ELF ones, every C symbol prefixed with `_` (`_main`, `_printf`,
`___nexa_runtime_error`), and the runtime helpers calling the macOS libc
instead of raw syscalls. UI programs are not supported on Intel Mac
(UI targets Windows x86-64 and Apple Silicon; see below).

Select the target with `ilico build --target x86_64-apple-darwin`
(or the library API). Linking uses the compiler command in
`ILICO_MACOS_CC` (default `zig cc -target x86_64-macos.11.0-none`); Zig
bundles the macOS SDK, so it can assemble and link Mach-O binaries on
Linux. The `tests/macos_test.rs` suite pins the Mach-O conventions and
checks that programs link into a valid Mach-O 64-bit x86_64 executable
when the toolchain is present, and passes vacuously otherwise. Note that
a Mach-O binary cannot be *run* on Linux — there is no Mac or macOS
emulator here — so the tests verify assemble + link, not runtime output.

## macOS (Apple Silicon, arm64)

Apple Silicon Macs are the fifth target (`src/codegen/macos_arm.rs`),
selected with `ilico build --target aarch64-apple-darwin`. Like Intel
Mac it links through Zig (`zig cc -target aarch64-macos...`, overridable
via `ILICO_MACOS_ARM_CC`), because the Apple SDK cannot be redistributed
for use on Linux. UI programs target Apple Silicon as well, but
real Mac windows are not yet verified — headless only so far. ARM
Windows is not a native target (x86-64 binaries run via Prism
translation).

## Structs

A struct groups named fields of different types under one name. Field
types are `Int`, `Float`, `String`, `Bool`, or another struct name;
fields are read with `.` and assigned the same way.

```nexa
struct Point {
    x: Int
    y: Int
}

struct Player {
    name: String
    pos: Point
    hp: Int
}

let p = Point { x: 10, y: 20 }
print(p.x)   // 10
p.x = 30

let player = Player { name: "rintaro", pos: p, hp: 100 }
print(player.pos.x)  // 30
```

A struct value is a pointer to a heap block holding its fields, so
`let q = p` aliases the same block (like an array): assigning a field
through one name is visible through the other. Struct blocks are
reference counted like strings, including their string and struct
fields, so a struct created in a loop is freed when it is replaced.
Structs can be action parameters (their type is inferred from the call
site) and UI state. A struct cannot be printed or compared with `==`;
print or compare its fields instead. Every declared field must be
given exactly once in a literal.

## Enums

An enum is a closed set of variants. A variant may carry payload
values; construction is always qualified, and `match` takes a value
apart. Match arms must cover every variant (or end with a `_`
wildcard arm), and payload bindings are immutable.

```nexa
enum Shape {
    Point
    Circle(Float)
    Rect(Float, Float)
    Label(String)
}

var shape = Shape.Circle(2.0)
print(shape)                  // Shape.Circle(2.0)
print(shape == Shape.Circle(2.0))  // true
match shape {
    Point { print("point") }
    Circle(r) { print(r) }
    Rect(w, h) { print(w + h) }
    Label(text) { print(text) }
}
```

Payload types are `Int`, `Float`, `String`, `Bool`, a struct, another
enum, or an array (`Items([Int])`). Enums can be recursive, so a
linked list is `enum List { Cons(Int, List), Nil }`. Equality compares
the variant and then the payloads. An enum that carries an array
(somewhere inside) cannot be printed or compared with `==`; match it
and handle the array itself. Enum values are reference counted like
structs, including heap payloads; releasing a deep recursive chain
runs in constant stack. A reference cycle (a value that reaches
itself through struct fields) is never freed — it leaks, but does not
crash.

Enums can be generic, and `Option<T>` / `Result<T, E>` are built in
as ordinary generic enums (`Some`/`None`, `Ok`/`Err`):

```nexa
action load(ok) {
    if ok {
        return Result.Ok("data")
    }
    return Result.Err("missing")
}

match load(true) {
    Ok(text) { print(text) }
    Err(msg) { print(msg) }
}
print(Option.Some(1))        // Option.Some(1)
var maybe = Option.Some(1)
maybe = Option.None          // the context pins Option<Int>
print(Option<Int>.None)      // explicit type arguments also work
```

Type arguments are inferred from payload values and context: an
action returning `Result.Ok(text)` on one path and `Result.Err(msg)`
on another returns `Result<String, String>`. A value whose type
argument nothing pins down (`let x = Option.None` on its own) is an
error asking for context or explicit type arguments. Your own
generic enums work the same way (`enum Box<T> { Full(T), Empty }`,
up to 4 type parameters).

## Arrays

An array literal holds elements of one type, and elements are read and
written by index. Indexing is bounds-checked: a negative or out-of-range
index traps with `file:line:col: index out of bounds` and exits 1. `len()` returns the
length of an array or a string.

```nexa
let scores = [10, 20, 30]
print(len(scores))  // 3
print(scores[1])    // 20
scores[0] = 99

action sum(arr) {
    var total = 0
    var i = 0
    while i < len(arr) {
        total = total + arr[i]
        i = i + 1
    }
    return total
}
print(sum(scores))  // 149
```

`for` iterates an array (not a string): the iterable is evaluated
once, and the item (and optional index) are immutable bindings scoped
to the body. Appending to or rebinding the array variable inside the
body does not change what is iterated; element writes and
`remove_at` act on the shared array and are visible to later
iterations. `break` leaves the innermost loop and `continue` jumps
to its next iteration; both work in `while`, `repeat` and `for`, and
are compile errors outside a loop.

An array is a heap value with a length header, so `let b = a` aliases the
same elements (like a struct): writing through one name is visible
through the other. Arrays cannot be printed or compared with `==`; print
or compare their elements instead. Mixed element types are rejected.
Empty literals (`var xs = []`) are accepted: the element type is
inferred from the first `append`, assignment, or use, and an empty
array whose type is never determined is a clear error. An array
parameter's element type is inferred from the call site.

## Modules (import)

Split a program across files and reuse libraries:

- `import "utils.nexa"` loads a file relative to the importing file.
  `import "lib/helpers.nexa"` works for subdirectories.
- `import mylib` loads a package declared in ilico.toml `[dependencies]`
  (added with `ilico add mylib`, `ilico add --git <url>`, or
  `ilico add mylib --path ../mylib`); it resolves to that package's
  entry file.

The imported file's statements run at the import point, in program order,
before the importing file's later statements, and its actions and
declarations become part of the one program namespace (a file is loaded
once, even when several files import it). Circular imports are an error.
An imported file can also hold a UI program's helper actions: a UI program
may contain the app and action declarations, but no other top-level
statements. Errors name the file they live in, including imported files.

## NEXA UI

A UI program is a whole program: `app("Name") { ... }` is the only
top-level item. It declares `state` values and exactly one `Window`.
State is mutable, its type is inferred from the initializer (including
arrays — `state todos = []` works), and the UI re-evaluates whenever
state changes. Components are `Window`, `Column`, `Row`, `Container`,
`Text`, `Button`, `TextField`, `Checkbox`, `Spacer`, `Divider`,
`Image`, `Tabs`, and `Scroll`, with `ForEach` list rendering and
conditional rendering; common properties are `width`, `height`,
`padding`, `margin`, `spacing`, `background` (a `"#RRGGBB"` string),
`align` and `visible`, plus `title` and `size(w, h)` on `Window` only.
UI programs can persist text with `save_text` / `load_text` (paths are
not sandboxed). UI targets Windows x86-64 and Apple Silicon Mac;
real windows on both are not yet verified (headless-verified only),
and Intel Mac UI is excluded.
Events are `on_click { ... }` on `Button` and `on_change(value) { ... }`
on `TextField` (String) and `Checkbox` (Bool); handler bodies are normal
NEXA statements, and `TextField`/`Checkbox` must be bound to a `state`
variable of the matching type. A `Checkbox` can take a display label
first — `Checkbox("Agree", checked)` — where the label is any String
expression; without one, `Checkbox(checked)` shows the variable name.

```nexa
app("Counter") {
    state count = 0

    Window {
        title("Counter")
        size(480, 320)

        Column {
            spacing(12)
            padding(16)

            Text("Hello, NEXA!")
            Text(count)

            Button("Increment") {
                on_click {
                    count = count + 1
                }
            }

            Button("Reset") {
                on_click {
                    count = 0
                }
            }
        }
    }
}
```

UI programs compile to native binaries through the same pipeline (see
`examples/ui_counter.nexa`, `examples/ui_form.nexa`, and `examples/ui_calculator.nexa`). The backend is a
native UI runtime (`src/ui/runtime.c`), not HTML/CSS/JS and not a browser:

- **Windowed backend (GTK 3):** when a display is available, the binary
  opens a real native window and updates its widgets in place after every
  event. GTK is linked through hand-written declarations; if GTK cannot be
  linked on the build machine, the program still builds and runs headless.
- **Headless backend:** otherwise, and with `NEXA_UI_HEADLESS=1`, the
  binary prints a snapshot of the UI tree to stdout and reads events from
  stdin: `click <button label>`, `type <field key> <value>`,
  `toggle <checkbox key>`, `help`, `quit` (EOF also exits). Each event
  re-renders, so state changes are visible in the next snapshot. This is
  the backend the tests use.

## Standard builtins

Beyond `print` / `assert` / `len` / `append` / `split`:

- **Strings and conversions:** `substring(s, start, length)` and
  `char_at(s, i)` (a 1-byte `String`; there is no Char type) index
  bytes, like `len(s)`, and clamp instead of trapping — out of range
  reads as `""`, a length past the end is truncated, and negative
  indices do not count from the end. `to_string(x)` renders an
  `Int` / `Float` / `Bool` exactly as `print` does.
  `parse_int(s)` / `parse_float(s)` accept surrounding whitespace
  and a sign and require the whole text to be one number; anything
  else reads as `0` / `0.0` (failure is a value, not an error), and an `Int`
  overflow clamps to the `Int` range.
- **Files:** `save_text(path, text)`, `load_text(path)` (missing file
  reads as `""`; paths are not sandboxed).
- **CLI:** `args()` is the command-line arguments after the program
  name, as `[String]` (`[]` when there are none). `exit(code)` ends
  the program with that exit status (flushing output first; the code
  is handed to the OS as-is). `eprint(value)` is `print` to stderr,
  for `Int` / `Float` / `String` / `Bool` values.
- **datetime:** `now()` (Unix seconds), `today()` and
  `format_datetime(ts)` in the local timezone. Display only — no
  parsing or arithmetic yet.
- **JSON:** `json_has(json, key)`, `json_get_string/int/float/bool`,
  `json_escape(s)`. Top-level object keys only; a missing or
  wrong-typed value reads as `""` / `0` / `0.0` / `false` (use
  `json_has` to distinguish).
- **HTTP:** `http_get(url)`, `http_post(url, body)`, `http_status()`,
  and `http_get_headers(url, headers)` /
  `http_post_headers(url, body, headers)` where headers are
  `[String]` entries like `"Authorization: Bearer ..."`. Transport is
  the system `curl` executed directly without a shell: http/https
  only (including redirects), URL credentials rejected, redirect
  limit 5, timeouts, a 10 MiB body cap, and certificate verification
  always on. Tokens never appear in argv. Note that curl forwards
  custom headers such as `X-Api-Key` on cross-host redirects — put
  secrets in `Authorization`, which curl strips cross-host. HTTP
  needs `curl` at runtime (absent means `""` / status 0); there is no
  PUT/DELETE or response-header access yet.

## Known limits

- Real Windows / Mac execution of new code paths is not yet verified
  (x86-64 Linux verified; aarch64 via QEMU and Windows via Wine in
  tests, macOS assemble + link). UI windows on Windows / Apple
  Silicon are headless-verified only; Intel Mac UI is excluded.
- HTTP depends on the system `curl`; JSON reads top-level keys only;
  datetime is display-only.
- Packages need `git` on your machine, exact versions only, and index
  trust rests on PR review. `save_text` / `load_text` paths are not
  sandboxed.
- No map type yet
  — see the [roadmap](https://github.com/orgs/NEXA-New-Language/projects/1).
- Reference cycles through struct/enum fields leak (never freed, no
  crash). Printing or comparing a very deep recursive value can hit
  the stack limit and report a runtime error instead of completing.
- Generic enums are monomorphized: at most 256 distinct
  instantiations per program and type nesting 64 deep. A generic
  enum defined in terms of a larger instantiation of itself
  (`enum Bad<T> { Wrap(Bad<Option<T>>) }`) is rejected.

## Native runtime behavior

Generated programs on x86-64 Linux use the System V AMD64 ABI. The backend maintains 16-byte
stack alignment, supports integer and floating-point register/stack arguments,
and emits runtime helpers for:

- String concatenation and equality.
- Checked integer division/modulo (divide-by-zero and signed overflow report a
  runtime error and exit with status 1).

Runtime errors (divide by zero, index out of bounds, integer overflow,
assertion failure, stack overflow, a failed `save_text`, ...) name the
source location that trapped, in the same style as compile errors:
`main.nexa:3:7: integer divide by zero`. Only the file's base name is
embedded, never the build machine's paths.
- Floating-point remainder via `fmod`.
- Printing integers, floats, strings, and booleans.

Heap strings, structs, and arrays are reference counted and freed when
their count reaches 0 (see Memory freeing). Array release is
element-aware: releasing an array also releases its string, struct, and
nested-array elements.

The backend also applies a small set of safe optimizations at code
generation time:

- Constant folding of pure literal expressions (arithmetic, comparisons,
  boolean logic, string concatenation). Division or modulo by zero is never
  folded, so it still traps at runtime as specified.
- In-place updates for integer self-assignments (`i = i + 1` becomes a
  single `add` on the variable's slot).
- Comparison peepholes: a variable compared against a constant becomes a
  single memory-vs-immediate `cmp`, and `if`/`while` conditions jump
  directly off the flags instead of materializing a 0/1 first.
- Constant `if` conditions keep only the taken branch; `while false`
  emits nothing.

On the 10,000,000-iteration summation loop used for benchmarking, these
bring the release binary from about 20 ms to about 12 ms, on par with
`g++ -O2` for the same loop.

## Security

Generated native binaries are hardened by default:

- **Checked integer arithmetic.** Signed `+`, `-`, `*`, unary `-`,
  and in-place `x = x ± e` trap at runtime on overflow instead of
  silently wrapping: the program prints `integer overflow` to stderr
  and exits with status 1 (same mechanism as the pre-existing
  divide-by-zero and division-overflow checks). The constant folder
  uses checked arithmetic too, so an overflowing constant expression
  is never silently folded into a wrong value.
- **Position-independent executables.** Binaries link as PIE with
  full RELRO (`-z relro -z now`), a non-executable stack, and the UI
  runtime compiled with `-fPIE`. The benchmark loop is unaffected
  (still ~12 ms for 10M iterations, tied with `g++ -O2`).
- **Bounded string work.** Concatenation allocates exactly
  `len(a) + len(b) + 1` with an overflow check on the size, and the
  headless UI runtime reads stdin through a bounded buffer.

`tests/security_test.rs` covers the overflow traps and verifies the
binary is a PIE (`DYN`) with a `GNU_RELRO` segment.

## Lint

`ilico lint` reports advisory warnings without failing the build:

- unused variables (`let` / `var` / `const`), action parameters, and
  UI `state` that is never read (an assignment is a write, not a read);
- unused actions that are never called;
- shadowing: a declaration that hides a variable from an outer scope.

Warnings render with the file, line, column, and source line, like
errors, but are headed `Warning:` and never stop compilation.
`tests/lint_test.rs` covers the rules, including a clean run over the
UI counter example.

## Project system notes

`ilico.toml` and `ilico.lock` are the project files. Dependencies come
from the curated index (`ilico add math`, `ilico search`), a git URL
(`ilico add --git <url> --tag v0.1.0`), or a local path. Git checkouts are
cached under `~/.cache/ilico/git/` (`ILICO_CACHE_DIR` overrides the
cache root; `ILICO_OFFLINE=1` forbids fetching and `ILICO_INDEX_URL`
overrides the index). `ilico.lock` pins the full commit SHA
(`git+<url>#<SHA>`), so cached commits rebuild offline and only
`ilico update` fetches. Dependencies resolve transitively and are
cycle-checked and verified against `ilico.lock` during builds. There is no
build-time code execution, but dependency code runs with the program's full
runtime permissions — only add packages you trust.
`import mylib` resolves a package dependency to its entry file and merges its
source into the program (see Modules (import)).

## Repository layout

- `src/syntax`: lexer, tokens, AST, parser.
- `src/semantics`: scope/type checking and typed analysis output.
- `src/codegen`: native assembly backends (x86-64 Linux, AArch64,
  Windows x86-64, Intel Mac, Apple Silicon Mac) and runtime helpers.
- `src/imports.rs`: the `import` loader.
- `src/ui`: NEXA UI support and the native UI runtime (`runtime.c`).
- `src/project`: manifest, lockfile, dependency resolution, builder, templates.
- `src/cli`: project command handlers.
- `examples`: UI examples (`ui_counter.nexa`, `ui_form.nexa`,
  `ui_calculator.nexa`).
- `tests`: syntax, semantics, native codegen, manifest, project, and UI tests.

<!-- CI retrigger: CodeQL run was not created for the previous head. -->
