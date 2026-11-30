# structfs-repl

Interactive REPL for StructFS.

## Installation

```bash
cargo install --path packages/repl
# or
cargo run -p structfs-repl
```

## Usage

```bash
$ structfs

  _____ _                   _   _____ ____
 / ____| |                 | | |  ___/ ___|
| (___ | |_ _ __ _   _  ___| |_| |_  \___ \
 \___ \| __| '__| | | |/ __| __|  _|  ___) |
 ____) | |_| |  | |_| | (__| |_| |   |____/
|_____/ \__|_|   \__,_|\___|\___|_|

Type 'help' for available commands, 'exit' to quit.

6 mount(s) / >
```

Pass `--vi` or `--emacs` to choose the line-editing mode; otherwise
`STRUCTFS_EDIT_MODE` (an unrecognised value is reported and ignored), then
the inputrc's `set editing-mode` directive, then a vi-family
`EDITOR`/`VISUAL` decide; the default is emacs. In emacs mode Ctrl-D on an
empty line exits, as in readline, and deletes the character under the
cursor otherwise.

## Commands

| Command | Aliases | Description |
|---------|---------|-------------|
| `read [path\|@reg]` | `get`, `r` | Read the value at a path or register |
| `write <path> <json\|@reg>` | `set`, `w` | Write a value to a path or register |
| `ls [path]` | | List the child names at a path |
| `cd <path>` | | Change the current path |
| `pwd` | | Print the current path |
| `mounts` | | List mounts and their configs (read /ctx/mounts) |
| `registers` | `regs` | List all registers |
| `help [topic]` | `?` | Show help (try: help ctx/http) |
| `exit` | `quit`, `q` | Exit the REPL |

## Default Mounts

The REPL starts with these mounts (this table is checked against the code):

| Path | Description |
|------|-------------|
| `/ctx/repl` | REPL documentation |
| `/ctx/http` | HTTP broker (background threads) |
| `/ctx/http_sync` | HTTP broker (sync, blocks on read) |
| `/ctx/sys` | System primitives (env, time, random, proc, fs); unconfined filesystem access |
| `/ctx/registers` | Registers (session-local named values) |
| `/ctx/help` | Documentation system |

`/ctx/sys` can read and write any file the REPL process can: it is not
confined to a directory. Rooting only `sys` is not confinement: through
`/ctx/mounts` a user can still mount `local`, `log` and `recording` stores
at any host path, and `http` stores, brokers and edge `network` mounts. Embedders that need a
confined REPL use the shipped factory:

```rust
let factory = ConfinedReplStoreFactory::new(root)?; // .with_network(true) to allow HTTP and the edge
let core = ReplCore::with_context(StoreContext::confined(factory));
```

| Mount type | Under `ConfinedReplStoreFactory` |
|------------|----------------------------------|
| `sys` (including `/ctx/sys`) | `SysStore::rooted(root)`: fs inside `root` (reported root-relative), empty `env`/`proc/self/env`, read-only `proc/self/cwd` of `"/"`, `proc/self/args` of `[]`, no `proc/self/exe`; pid, clocks and randomness are not confined |
| `local`, `log`, `recording` | `path` relative to `root`, or absolute inside it; must stay inside after symlink resolution, and `..` is refused (`PermissionDenied`); recordings never follow symlinks |
| `http`, `httpbroker`, `backgroundhttpbroker`, `network` with `"edge": true` | `PermissionDenied` unless `with_network(true)`; `StoreContext::confined` then also leaves out the default `/ctx/http` and `/ctx/http_sync` |
| `memory`, `repl`, `registers`, `network` (in-memory) | unchanged |

Checks happen when a mount is created; a process that swaps a directory for
a symlink afterwards is outside the guarantee.

## Embedding

`ReplCore` runs the command loop against any `IoHost`; every type a host
builds has a public constructor (`InputLine::new`, `Output::normal` and
friends, `PromptConfig::new`), so hosts can be written outside this crate
(the `IoHost` rustdoc has a complete example).

## Mount types

Write a config to `/ctx/mounts/<name>` to mount a store at `/<name>`;
write `null` to unmount. `read /ctx/mounts` is a map from mount name to
config. Names that are not one path component (`ctx/sys`) are listed, and
read, by their `PathComponent::encode` spelling (`ls` shows both, e.g.
`ctx/sys (_N_…)`); `/ctx/mounts/ctx/sys` also still reads the config.

Listings keyed by name are maps: `read /ctx/registers` maps each register
to a link, `read /ctx/help` maps each topic to a link to its docs (at the
topic's spelled address). The names `meta` and `search` (help) and `docs`
(registers) are reserved: a mount at `/meta` is no help topic, and a
register named `docs` is refused.

| `type` | Fields | Store |
|--------|--------|-------|
| `memory` | | In-memory store (lost on exit) |
| `local` | `path` | A JSON document on disk, saved atomically after every write |
| `http` | `url` | HTTP client for a base URL: read is GET, write is POST |
| `httpbroker` | | Sync HTTP request broker |
| `backgroundhttpbroker` | | Background HTTP request broker (`asynchttpbroker` is accepted as an alias) |
| `log` | `path` | A JSONL append log; page with `entries/from/{n}` |
| `recording` | `path` | A recorded `fw` run's directory, read-only |
| `network` | `interfaces`, `names` | The `structfs.network` profile over an in-memory network (`structfs-net`'s `MemoryNetwork`) |
| `network` | `"edge": true`, `allow`, `publish`, `publish_udp`, `links`, `allow_unpublished`, `wait_ms` | The profile over host TCP/UDP, behind a `Policy` whose fields are a `PolicyConfig`'s: `allow` lists outbound `host:port` patterns, `publish` maps `{"guest": PORT, "host": "ADDR:PORT"}` (`publish_udp` adds `replies`), `wait_ms` bounds a blocking `ready` read |
| `sys`, `repl`, `registers` | | The built-in stores |

The help store at `/ctx/help` is built in and indexes every mount's docs;
it is not a mount type. Factory failures keep their typed errors (a bad
`http` URL or a missing `recording` directory is `InvalidArgument`).

A `recording` mount lists each log and directory by its name on disk,
linked to its `PathComponent::encode` spelling (so `fw-demo` is reachable);
each log reads as a `log` mount does, with the `entries` link its root
holds pointing at the log's path in the recording.

A `network` mount serves TCP and UDP as paths (Isotope spec 15; `help
<mount>` shows every path). Nothing parks except `ready` paths. In the
in-memory network everything moves as commands run, so a `ready` read that
is not ready at once is `Conflict` rather than a REPL that waits forever.
On the edge a `ready` read blocks the command until the host socket is
ready, for at most `wait_ms` (default 30000), then fails
`DeadlineExceeded`. The policy refuses everything it is not told:
connects only to `allow` patterns (and `links`), listens only on
`publish`ed guest ports unless `allow_unpublished`. A wildcard never admits
a loopback or unspecified host (`localhost`, `127.0.0.1`, `::1`, however
spelt), and the policy checks the address a name resolves to, so a name
that resolves to loopback is refused too. A rule naming a local host
(`127.0.0.1:8080`) admits it: the REPL edge keeps the host's loopback
reachable (the REPL user is the host), so an edge mount, and so
`with_network(true)` in a confined REPL, can grant it. Every network mount
also serves `observe`, the host's read-only view of its own handles and
byte counters (`observe/endpoints/self`). Unmounting closes every handle,
waits at most 1 s in all for connections to drain and the socket tasks to
stop, and returns with host ports free.

```bash
> write /ctx/mounts/net {"type": "network"}
> @l write /net/tcp/listen {"port": 7}
> @c write /net/tcp/connect {"to": "127.0.0.1:7"}
> @s read *@l/accept                 # {"path": "tcp/conns/1"}
> write *@c/tx "hello"
> read *@s/rx/64                     # the bytes "hello"
> write *@c null                     # close; the peer reads EOF next
> write /ctx/mounts/web {"type": "network", "edge": true, "allow": ["example.com:80"], "wait_ms": 5000}
```

`*@s` dereferences the Reference `accept` returned. A Reference is
relative to the store that minted it, so a register captured from a read
remembers the path it was read from and `*@reg` rebases the Reference's
`path` on that store's mount (`/net/tcp/conns/1`). The overlay's own
links (a listing's entry for a mount or help topic beneath it, read out
of a captured listing with `@t read @l/odd`) and References written by
hand are relative to the root; `write @b @a` keeps `@a`'s origin. String
registers name the path as written.

## Examples

```bash
# Create an in-memory store
> write /ctx/mounts/data {"type": "memory"}
ok

# Write some data
> write /data/users/1 {"name": "Alice", "email": "alice@example.com"}
ok

# Read it back
> read /data/users/1
{
  "email": "alice@example.com",
  "name": "Alice"
}

# Make an HTTP request with the sync broker: write queues, read executes
> write /ctx/http_sync {"method": "GET", "path": "https://httpbin.org/get"}
ok
→ /ctx/http_sync/outstanding/0

> read /ctx/http_sync/outstanding/0
{
  "status": 200,
  "body": {...}
}

# The background broker at /ctx/http starts the request on write; reading
# the handle returns its status, and response/wait parks until it is done
> @req write /ctx/http {"method": "GET", "path": "https://httpbin.org/get"}
> read *@req
> read *@req/response/wait

# Get help: topics are keyed by mount path
> read /ctx/help
> read /ctx/help/ctx/http
> read /ctx/help/ctx/repl/commands
```

## Registers

Registers store command output for later use:

```bash
# Capture output to a register
> @result read /ctx/sys/time/now

# Read from register
> read @result
"2024-01-15T10:30:00Z"

# Dereference register to use its value as a path
> @handle write /ctx/sys/fs/open {"path": "/tmp/file", "mode": "read"}
> read *@handle          # Uses handle value as path
> read /foo/*@handle     # Interpolation anywhere in path

# Work inside a register: cd, ls, read and write resolve @name alike
> cd @result

# Delete a node inside a register, or the register itself (null deletes)
> write @config/old null
> write @config null

# List all registers
> registers
```

`cd`, `help`, `registers` and `exit` are not capturable, so `@name cd ...`
is not a capture (the highlighter marks it). Register names
that are not path components (`@my-reg`) are addressed by their
`PathComponent::encode` spelling under `/ctx/registers`.

## Features

- **Syntax highlighting**: the value of a `write` is highlighted where `write` itself parses it, and an `@name` capture prefix as a register
- **Tab completion**: Complete commands with Tab, including after an `@name` capture prefix (capturable commands only)
- **History**: Command history persisted across sessions
- **Registers**: Store and reuse command output with `@name` and `*@name`
- **Vi mode**: `--vi`/`--emacs`, then `STRUCTFS_EDIT_MODE`, then the inputrc's `set editing-mode`, then a vi-family `EDITOR`/`VISUAL`

## Path Syntax

| Syntax | Description |
|--------|-------------|
| `/foo/bar` | Absolute path from root |
| `foo/bar` | Relative to current directory |
| `..` | Parent directory |
| `../foo` | Relative path going up |
| `/` | Root |

Trailing slashes are normalized (`/foo/` = `/foo`).
