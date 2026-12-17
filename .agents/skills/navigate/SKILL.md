---
name: navigate
description: Fast structural code navigation using shell tools (rg, ctags, git, python/tree-sitter) to map symbols, definitions, callers and file outlines without reading whole files into context.
---

# Structural code navigation

Locate the exact lines that matter before reading them. Reading whole files to
find one function wastes context budget and degrades recall.

## 1. Map the layout first

List tracked or non-ignored files by directory or extension:

```sh
rg --files
rg --files src/ -g '*.rs'
```

Use `find` when `rg` is unavailable.

## 2. Find definitions without opening the file

Anchor patterns to language declarations so matches are definitions, not every
mention:

```sh
# Rust
rg -n '^\s*(pub(\([^)]*\))?\s+)?(async\s+)?(fn|struct|enum|trait|impl|type|const)\s+NAME\b'

# TypeScript / JavaScript
rg -n '^\s*(export\s+)?(default\s+)?(async\s+)?(function|class|interface|type|const)\s+NAME\b'

# Python
rg -n '^\s*(async\s+)?(def|class)\s+NAME\b'

# Go
rg -n '^(func(\s*\([^)]+\))?\s+|type\s+)NAME\b'
```

## 3. Outline a single file

Print top-level declarations with line numbers instead of dumping a 1,000-line
file:

```sh
rg -n '^\s*(pub(\([^)]*\))?\s+)?(async\s+)?(fn|struct|enum|trait|impl|mod)\b' path/to/file.rs
```

When `ctags` (Universal Ctags) is installed, extract a structured symbol list:

```sh
ctags -x --sort=no path/to/file.rs
```

## 4. Trace callers and references

Use word boundaries and restrict by file type to avoid noisy matches in docs or
comments:

```sh
rg -n -w 'symbol_name' --type rust
rg -n -w 'symbol_name' --glob '!tests/**' --glob '!docs/**'
```

For large result sets, count per file first to spot the hot spots:

```sh
rg -c -w 'symbol_name' | sort -t: -k2 -nr | head -n 20
```

## 5. Read only the needed slice

Once line numbers are known, read the exact span with `nl`/`sed`:

```sh
sed -n '120,185p' path/to/file.rs | nl -ba -v 120
```

Only read a whole file when it is short (~150 lines) or when you must inspect
every branch in it.
