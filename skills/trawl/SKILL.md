---
name: trawl
description: Find files and folders anywhere on this Windows PC in milliseconds, by name, path, size, date, type, content or media properties. Use when you don't already know where something is, before dir /s, Get-ChildItem -Recurse, find or a wide glob, and to see what fills a disk.
---

# Trawl

`trawl` searches an index of every file on the PC, usually in milliseconds. The index follows changes on the disk.

```
trawl 'invoice ext:pdf dm:thisyear'     search, best match first
trawl 'in:. type:code content:api_key'  grep, but only the files the index picks
trawl 'ext:docx;pdf content:"net 30"'   text inside documents
trawl -s size -n 10 'in:C:\Users file:' biggest files below a folder
trawl 'sizedupe: size:>100mb' -s size   candidates for duplicates
trawl du 'C:\Users'                     what takes up space
trawl spec                              full query syntax
```

- Pass the whole query as one quoted argument. Space = AND, `|` = OR, `!` = NOT.
- A path with spaces needs inner quotes: `trawl 'in:"C:\Program Files" ext:exe'`.
- `content:`, `width:`, `artist:` and similar filters read the files themselves, so narrow the search with `ext:` or `in:<folder>` first.
- Use `--paths` for piping and `--json` for parsing. Exit code 1 means nothing matched.
- Read every `note:` line. It tells you when the index is incomplete, when only some of the files were read, or when nothing matched and Trawl searched a close spelling instead. With `--paths` or `--json` Trawl does not try close spellings.
- A file you have just written is found at once.
- With MCP, use the `search`, `disk_usage` and `syntax` tools instead. `search` takes several `queries` at once.
