# Trawl

Trawl finds files on Windows by name, size, date or content, usually within milliseconds. It is made for people and for AI agents.

- `trawl-gui.exe`: a search window that filters as you type.
- `trawl.exe`: the same index on the command line, and as an MCP server.
- It contains no AI model and sends nothing to the internet.

## Build

```
cargo build --release
```

This writes the two programs to `target\release`. They need no other files.

`powershell -ExecutionPolicy Bypass -File package\build.ps1` makes `target\Trawl.zip`, which you can pass on. It holds the programs, an installer, the skill and a short guide. The build stops if one of the programs contains the path of your user folder.

`powershell -ExecutionPolicy Bypass -File check.ps1` runs clippy and all tests.

## Run

```
trawl report ext:pdf        search (the indexer starts by itself)
trawl gui                   open the window
trawl install               read NTFS drives directly: asks for admin once
trawl uninstall
```

Trawl works without admin rights. It then reads the folders you can open and follows the change journal of each NTFS drive.
The first scan takes seconds on an SSD and can take several minutes on a hard disk. You can already search what has been read. Your own folder is read first.
Later starts continue where the last one ended.

With `install`, the two programs are copied to `C:\Program Files\Trawl` and a logon task runs the indexer with admin rights. It then reads each drive's file table directly, which is faster and includes folders you cannot open.
It also puts Trawl into the start menu, the search path and the menu of every folder.

Drives inside the PC are indexed. External and network drives are left out until you tick them in the window's menu under Drives, or with `trawl drives E: on`. You can switch off any drive the same way.
Trawl remembers these choices by drive letter. It knows the network drives that Windows connects at logon, and reads them again at each start.

To index only some folders, list them in `config.json` (`%LOCALAPPDATA%\Trawl`, or `C:\Program Files\Trawl\data` when installed):

```json
{ "roots": ["C:", "D:\\Projects"] }
```

## The window

| Key | |
|---|---|
| Enter, Ctrl+Enter | open, show in folder |
| Ctrl+Shift+Enter, Alt+Enter | open as administrator, properties |
| Ctrl+Shift+C, F2, Del, Shift+Del | copy path, rename, recycle, delete |
| Ctrl+P, Ctrl+G | preview, thumbnails |
| Ctrl+D, Ctrl+S, Ctrl+T | bookmark, export the list, stay on top |
| Up | earlier searches |
| F1, F10 | syntax, menu |

The right mouse button shows the menu of Explorer.
In Trawl's own menu you can have it start with Windows and wait in the background for a shortcut that you choose.
If a search finds nothing, Trawl tries close spellings.

With Microsoft Office installed, the preview shows Excel, Word, PowerPoint and Visio files as those programs do. Without it, or when a file is damaged, it shows their text, as it does for the older `.doc` and `.rtf`.

## Connect an agent

```
claude mcp add --scope user trawl -- "C:\Program Files\Trawl\trawl.exe" mcp
codex mcp add trawl -- "C:\Program Files\Trawl\trawl.exe" mcp
```

Tools: `search`, `disk_usage`, `syntax`, `show` (opens the window for you). Agents with a shell can use `skills/trawl/SKILL.md` instead.
A search started after a change on an NTFS drive sees that change.

## Query syntax

`trawl spec`, or [src/spec.txt](src/spec.txt). Most queries written for voidtools Everything work as they are.

## Speed

`trawl bench` compares Trawl with Everything, which has to be running. Both get the same files and the same queries, and the report says where their numbers of matches differ.
`trawl bench --cores 2` limits Trawl to two logical processors, while Everything may use all of them.

One run on a Ryzen 9 9950X3D with 6.17 million files, against Everything 1.4.1.1032:

| | Everything | Trawl |
|---|---|---|
| `a`, 3.9 million matches | 18.9 ms | 0.08 ms |
| `report` | 30.3 ms | 0.28 ms |
| `config json` | 28.7 ms | 0.43 ms |
| `parent:C:\Windows` | 213 ms | 0.09 ms |
| `C:\Windows\ .dll` | 33.2 ms | 1.08 ms |
| `regex:[0-9a-f]{32}` | 265 ms | 1.85 ms |
| `ext:inf content:netservice` in `C:\Windows\INF` | 438 ms | 21.6 ms |
| time until a new file is found | 979 ms | 1.2 ms |
| memory while idle | 401 MB | 66 MB |
| index on disk | 233 MB | 478 MB |

Over all 32 name searches Trawl was 172 times faster on average (geometric mean), at least 31 times, and 100 times or more in 21 of them.
Limited to two logical processors it was 221 times faster on average, and at least 9 times.

## Security

- The indexer listens on a local named pipe that only your account and SYSTEM can open. Remote clients are refused.
- The elevated indexer never runs programs, never writes to a path a client names, and ignores the test overrides `TRAWL_PIPE`, `TRAWL_ROOTS` and `TRAWL_DATA`.
- `content:` and other conditions on what is in files are checked in your own unprivileged process.
- Documents are read by the filters installed in Windows, in a separate process with low integrity. A damaged document can crash that process but not Trawl.
- The preview has Office itself show its documents, in Office's own process. A file marked as coming from the internet is shown that way only after a click, from a temporary copy without the mark. Word always gets a temporary copy in which proofing is turned off. Otherwise it opens a dialog about languages it has no tools for.
- Every program running as you can ask the elevated indexer for file names, including names in folders that program could not list itself.

## How it works

The index is one file that is mapped into memory. Windows loads the parts a search touches and drops them when memory is short.
It holds every distinct name once, an inverted index from pieces of names to names, and the files in the order of each column, so most searches read a few pages instead of every name.
Changes since the file was written are kept in memory and merged into every answer. When they pile up, a new file is written in the background.

`trawl check C: [folders]` (from an administrator prompt) compares what Trawl reads from the file table with the folders on disk, and tests live updates.

## License

[PolyForm Noncommercial 1.0.0](LICENSE.md). You may use, change and share Trawl for any noncommercial purpose. Commercial use is not allowed.
