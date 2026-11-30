# Native semantic navigation

`semantic_navigation` gives the model saved-file definitions and references
through an operator-started local language-server broker, `codex-nas-lsp`.
References include the declaration. The tool supports local, unrestricted read
environments; remote environments and restricted reads return `unavailable`
before socket inspection or connection. Multiple session environments are also
rejected as ambiguous. The operator registers roots and executables. The model supplies only an
operation, a relative source path, and a position.

The [broker contract](../.codex/design/nas-lsp-broker.md),
[language profiles](../.codex/design/nas-lsp-languages.md), and
[acceptance evidence](../.codex/design/nas-lsp-acceptance.md) define the supported
scope and distinguish real-server tests from interactive model-session tests.
This feature needs a fork build containing the broker and native extension.
Merging the implementation does not install a broker, enable a user service, or
change an active Codex installation.

## Workspace policy

Register canonical absolute directories and canonical absolute executable files
(resolve symlinks with `realpath`). Workspace IDs must be unique. Roots cannot
overlap, including entries with different languages, so register separate bounded
subprojects or worktrees. A session's working directory must be inside a registered
root; tool paths are relative to that root, even when the session starts in a
subdirectory. Each worktree has a separate worker identity.

The saved-file inventory is bounded to 2,000 regular files, 32 MiB total,
2 MiB per file, 10,000 visited directory entries, and 128 directory levels.
All non-`.git` files contribute to freshness, including project configuration,
ignored files, generated files, and files under `target`, `node_modules`, or
`.venv`. `exclude_dirs` does **not** exempt these inputs from hashing or limits.
An oversized workspace returns `workspace_too_large`; unreadable files,
symlinks, and special files also fail closed. Register an appropriately bounded
project rather than hiding mutable inputs with exclusions.

Saving, adding, or deleting an inventoried file invalidates the worker's saved
generation. Unsaved editor buffers are outside this interface. Locations outside
the registered root are not returned, and the tool does not rename or edit files.

Registration tells the broker where to index; it does not scan every checkout
on the host. The first query in a registered root creates a worker, snapshots
the bounded project, starts its server, and admits every saved file of that
language, including unopened dependents. The language profile then establishes
project readiness before navigation: Pyrefly lazy-blocking, TypeScript semantic
project membership, or rust-analyzer quiescence. Later queries reuse an unchanged
worker; saved source/configuration additions, edits, or deletions recreate it and
readmit the project. You do not select roots or trigger indexing in each prompt.

## Interactive trial

Operators can set `semantic_navigation_trial = true` under `[features]` in a
Codex profile. Use a matching app-server and broker build and the usual Codex
terminal launch, including via that profile's shared app-server. The trial
assigns each new persistent TUI root session with an eligible broker-registered
local working directory to one of two arms with equal probability. Control
sessions omit the tool from both the ordinary and Code Mode catalogs. All
delegated subagents in the same session and subsequent resumes keep the original
assignment. Existing sessions without an assignment, explicit forks, remote or
restricted-read workspaces and non-TUI launches are outside automatic enrollment.
Turning off the feature in the user profile or in managed requirements stops new
assignments. Project and per-session settings cannot change enrollment. Broker
registration is checked before assignment using the broker's normal checkout
and linked-worktree routing. For indexed workspaces, the checkout root and
registered project directories qualify, including ancestors on the path from
the checkout root to the project.
Individual lookups still enforce saved-file freshness and language support.

Assignments and per-turn counts are recorded under
`$CODEX_HOME/semantic-navigation-trials/v1/` with owner-only permissions. The
turn records contain active elapsed time, direct and Code Mode navigation calls,
and provider response counts with and without usage. They contain no prompts,
arguments, result content, or source paths. Join the records to native rollout
turn outcomes and provider token usage by session, thread, and turn. Missing
records or missing provider usage make token accounting incomplete. A tool call
records use of navigation and does not score the quality of the answer.

## Server installation

The pinned profiles use Pyrefly 1.2.0, Node 24.21.0 with
`typescript-language-server` 6.0.2 and TypeScript 6.0.3, and standalone
rust-analyzer 0.3.3089 from release 2026-10-19 with rustc 1.98.0. Use a private
tool directory outside every registered workspace. With Node 24.21.0 and npm 11.19.0 selected,
for example:

```bash
nav_tools="$HOME/.local/share/codex-navigation-tools"
mkdir -p "$nav_tools"
python3 -m venv "$nav_tools/pyrefly-1.2.0"
"$nav_tools/pyrefly-1.2.0/bin/python" -m pip install 'pyrefly==1.2.0'
npm install --prefix "$nav_tools/typescript-6.0.3" \
  --ignore-scripts --save-exact --no-audit --no-fund \
  'typescript-language-server@6.0.2' 'typescript@6.0.3'
```

Keep the generated package lock for repeatable `npm ci --ignore-scripts`
installs. TypeScript 7's native package does not supply this profile's JavaScript
tsserver interface; do not substitute an unpinned `typescript@latest`.

For Linux x86_64 GNU, provision the pinned standalone rust-analyzer from its
official release and verify the compressed asset before unpacking:

```bash
curl --fail --location \
  https://github.com/rust-lang/rust-analyzer/releases/download/2026-10-19/rust-analyzer-x86_64-unknown-linux-gnu.gz \
  --output "$nav_tools/rust-analyzer-2026-10-19.gz"
echo "8fde1c9dae81459f98e99eedae3654846a9166abea686306c26e57773be558da  $nav_tools/rust-analyzer-2026-10-19.gz" | sha256sum --check
gzip -dc "$nav_tools/rust-analyzer-2026-10-19.gz" > "$nav_tools/rust-analyzer-2026-10-19"
chmod 755 "$nav_tools/rust-analyzer-2026-10-19"
```

Resolve the resulting executable and JavaScript paths with `realpath` for the
registry below. The npm package entries are beneath `node_modules/` in that
private installation. The Node executable must also be canonical; a version
manager's shim is unsuitable. Keep the complete runtime trees and their parent
module directories controlled by the operator and immutable until broker
restart. Rust also needs a canonical real `rustc` from an operator-managed
1.98.0 toolchain: a rustup shim or mutable `stable` selector is unsuitable. The
worker uses that compiler only for version/target introspection; this profile
does not load its standard-library sources. Provisioning commands belong to
operator setup, not navigation calls.

## Registry

The broker reads one immutable TOML registry at startup. Both its registry file
and socket must be direct children of `/tmp/codex-daemon-UID/`, where `UID` is
the service user's numeric ID. This reserved directory is hidden from Codex
sandboxes. It must be owned by that user with mode `0700`; the registry must be
an owner-owned regular file with no group or other write permission, and cannot
be a symlink. The registry is limited to 64 KiB; unknown fields are rejected.

Use a pinned, operator-provisioned language-server installation outside the
workspace. Keep that installation and its dependencies unchanged while serving
queries. The broker does not download servers or accept a model-selected command.

Create the directory only if it does not already exist; if it exists, check its
ownership and permissions instead of replacing it:

```bash
nav_dir="/tmp/codex-daemon-$(id -u)"
if [ ! -e "$nav_dir" ]; then
  (umask 077; mkdir "$nav_dir")
fi
stat -c '%U %a %n' "$nav_dir"
```

Save the following as `$nav_dir/navigation.toml` with mode `0600`, replacing
`1000`, roots, and executable paths with your actual canonical paths. The
paths below are templates, not built-in host defaults. All three roots must
exist and must be separate; remove registrations you do not need. The arguments
and readiness values are required, not tuning hints.

```toml
socket_path = "/tmp/codex-daemon-1000/semantic-navigation.sock"

[limits]
max_workers = 2
max_queue_per_worker = 4
max_queries = 8
max_connections = 32
idle_ttl_secs = 60
memory_max_bytes = 1073741824
pids_max = 64

[[workspaces]]
id = "python-project"
root = "/srv/navigation/python-project"
language = "python"
executable = "/opt/navigation/pyrefly-1.2.0/bin/pyrefly"
args = ["lsp", "--indexing-mode", "lazy-blocking", "--threads", "1"]
source_extensions = ["py", "pyi"]
exclude_dirs = [".git"]
readiness = "pyrefly_lazy_blocking"

[[workspaces]]
id = "typescript-project"
root = "/srv/navigation/typescript-project"
language = "typescript"
executable = "/opt/navigation/node-24.21.0/bin/node"
args = ["/opt/navigation/typescript-6.0.3/node_modules/typescript-language-server/lib/cli.mjs", "--stdio"]
typescript_tsserver = "/opt/navigation/typescript-6.0.3/node_modules/typescript/lib/tsserver.js"
source_extensions = ["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"]
exclude_dirs = [".git"]
readiness = "typescript_project"

[[workspaces]]
id = "rust-project"
root = "/srv/navigation/rust-project"
language = "rust"
executable = "/opt/navigation/rust-analyzer-2026-10-19"
args = []
rustc = "/opt/navigation/rust-1.98.0/bin/rustc"
source_extensions = ["rs"]
exclude_dirs = [".git"]
readiness = "rust_analyzer_project"
```

Pool limits apply across all registered projects. Workers start on demand and
expire after the idle TTL. Changes to registrations require a broker restart.
A missing registered executable is allowed at startup and produces
`server_unavailable` when queried.

### Managed project indexes

A large Python, TypeScript, or Rust project can register an offline occurrence index
in the same broker. The producer uses a pinned compiler in an isolated
checkout snapshot. The broker reads its private SQLite artifact. Navigation
calls never launch a compiler or load project plugins for these entries.

```toml
[[indexed_workspaces]]
id = "studio"
checkout = "/srv/arcade/monorepo"
project = "apps/studio-ui"
language = "typescript"
inputs = ["apps/studio-ui", "packages/typescript-config", "package.json", "yarn.lock"]
database = "/srv/navigation/indexes/studio.sqlite3"
```

Use a canonical checkout directory and a private owner-only database directory
outside it. `project` selects the primary subproject for routing. `inputs`
includes the subproject and any explicitly admitted shared source and project
configuration inputs. Use `project = ""` for a standalone checkout. With `inputs = [""]`,
its scan starts at the checkout root. The manifest skips Git metadata, the
standard worktree directory and local dependency caches. For Python and
TypeScript, it reads language source and named configuration and lockfiles.
For TypeScript, explicitly list any other JSON files the producer uses, including
inherited compiler configuration and imported JSON source.
When the producer resolves imports against package source, `generated_dirs`
can exclude exact checkout-relative build output trees, such as `packages/ui/dist`.
Each tree must be inside a registered input and cannot contain an input or project root.
The managed profile bounds scans to 20,000 files, 80,000 directory entries,
4 MiB per input, 192 MiB total, and 128 directory levels. Its index limit is
2 GiB. The broker's query, deadline, framing, and kernel resource limits still
apply.

For Rust, set `project` to the Cargo workspace root or standalone package root
and register that directory as an input. Use disjoint project roots for
managed Rust and live rust-analyzer. The manifest hashes regular files under
the Cargo root, including Cargo manifests, lockfiles, toolchain settings, and
assets used by `include_bytes!` or `include_str!`. It skips the exact names
`.git`, `.worktrees`, `.venv`, `node_modules`, `.next`, `__pycache__`, and
`vendor` at any depth, plus paths listed in `generated_dirs`. Use
`generated_dirs` for the Cargo build output tree. Register ancestor Cargo
configuration files inside the checkout explicitly. The two possible names,
`.cargo/config` and `.cargo/config.toml`, may be registered before they exist.
Adding a registered file changes the fingerprint. A missing project manifest,
a Cargo manifest, lockfile, or toolchain file in an ancestor inside the
checkout, an unregistered ancestor Cargo configuration, or an in-scope
nonregular input such as a symlink, socket, or FIFO makes a Rust lookup fail
closed. Each successful request scans the saved inputs before and after the
lookup. Cold scans of large checkouts can exceed the request deadline.

Publish Rust indexes only from a sealed, read-only virtual source tree
populated with exactly the broker manifest's saved files. Isolate the
producer from the host checkout and its parent directories. Use a reviewed,
pinned crate graph, dependency bundle, and sysroot. Run the analyzer without
Cargo, build scripts, or procedural macro execution and without access to the
network. External workspace links, path dependencies, patched crates, and
include assets must resolve within the sealed inputs or the pinned bundle.
Source layouts that depend on other files are unsupported. Before publishing,
verify that the analyzer cannot read the host checkout, its parent
directories, or excluded checkout inputs.

Only `.rs` files are eligible for Rust queries and result locations. A managed
Rust producer can index a subset of the workspace and build targets. A
successful reference lookup or a successful definition lookup with zero
locations returns `reason: "index_scope_partial"` and `truncated: true`. Use
source search to check additional workspace code or build targets.

```toml
[[indexed_workspaces]]
id = "codex-rust"
checkout = "/srv/navigation/codex"
project = "codex-rs"
language = "rust"
inputs = ["codex-rs", ".cargo/config.toml", ".cargo/config"]
generated_dirs = ["codex-rs/target"]
database = "/srv/navigation/indexes/codex-rust.sqlite3"
```

You can pass a checkout-relative path or use a path relative to your current
directory. If both files exist, the checkout-relative path takes precedence.
Returned locations are checkout-relative, including shared source. Register each
linked checkout separately when using a fixed `database`. A nested Git checkout
must qualify for its own registration or for the prepared catalog below.

#### Sharing a prepared catalog with linked worktrees

For a repository with a trusted publisher, add a catalog binding to the indexed
workspace registration. Keep `database` in the same registration if the
configured primary checkout needs its existing fixed index as a fallback.

```toml
prepared = { catalog = "/srv/navigation/published/studio", publisher_checkout = "/srv/navigation/clones/monorepo" }
```

In this mode, `checkout` is the canonical primary checkout of the operator's
repository. The broker accepts that checkout and genuine linked worktrees
whose Git administration directory and reverse link match its `.git`.
Checkout and Git metadata must belong to the service user. The operator's
service group may share write access. In a registration with both sources, the
broker also accepts the explicitly configured `publisher_checkout` and its
verified linked worktrees when the publisher is present as an owned, canonical
primary checkout at startup. An unavailable or unsafe publisher checkout
leaves the configured primary and its linked worktrees available. The broker
logs a diagnostic if it skips publisher enrollment or detects a change to the
enrolled publisher's checkout or Git directory identity. After the publisher's
first clone or a replacement clone, verify the checkout and restart the broker
to enroll the new identity. Ordinary Git fast-forwards and newly published
generations take effect without a restart. Other independent clones need their
own explicit registration even if their remote or commit matches.
An explicit live language server registered within a linked worktree retains
precedence over automatic attachment for queries in its scope and language.

The publisher records its authoritative source commit and publishes a private
schema-version-1 `ready_for_broker` receipt at
`by-fingerprint/<manifest fingerprint>.json`. It pairs a read-only
`manifest.json` and `index.sqlite3` under
`generations/<manifest fingerprint>-<producer SHA256>-<manifest tool SHA256>/`.
The catalog and its artifact directories are canonical and owner-only. The
receipt includes the workspace, publisher checkout and Git common directory,
source and manifest-tool commits, manifest fingerprint, artifact paths,
producer, manifest-tool and database SHA-256 values, database size and verified
document count. A matching `candidate.json` can also serve during migration.
The publisher verifies the database digest before publication. The broker checks
the artifact's private read-only mode, size, and SQLite generation row.

The broker compares the immutable source manifest against the request
checkout's saved inputs and validates the SQLite generation against that
manifest and the configured publisher. All locations are relative to the
request checkout. Older matching worktrees keep using their retained artifact
after the publisher advances. With both sources configured, a trusted checkout
uses an exact prepared generation when available. Only the configured primary
checkout can use the fixed database when the catalog has no candidate or its
valid candidate has different saved inputs. The fixed database must match its
registered workspace, checkout, and saved inputs. A missing or unsafe catalog
directory, unreadable history, or invalid published artifact fails the lookup.
If a different candidate is present, each fallback lookup also reads its
bounded manifest and checks its SQLite generation before opening the fixed
database. When the available generations describe different saved inputs,
the lookup reports stale without changing the worktree or catalog.
Freshness covers the registered input files and the producer's declared project
dependencies.

To build or refresh an index, capture the selected project's input manifest:

```bash
codex-nas-lsp --config "$nav_dir/navigation.toml" --manifest studio > studio-inputs.json
```

Stage and verify the listed files against their SHA-256 values. Run the
pinned producer over that staged source with only the project's approved
dependency inputs. Normalize the compiler's document paths and positions
into the navigation artifact, binding it to the canonical checkout path,
workspace ID, and manifest fingerprint. Verify the saved manifest again
before publishing. Publish a complete mode-`0600` database using an atomic
rename. The version-1 artifact contains a single `generation(workspace,
checkout, fingerprint)` row, `documents(path)`, and `occurrences(path,
start_line, start_column, end_line, end_column, symbol, definition)`, with
checkout-relative paths and one-based Unicode scalar positions. Include
indexes for coordinate and symbol lookups. Set `PRAGMA user_version = 1`.

The broker verifies the saved input manifest against the artifact before
and after a lookup. An edit, addition, deletion or relevant config change
returns `stale` until an index for the new bytes is ready. A missing artifact
returns `indexing`. If the compiler leaves a source file outside its project,
lookups in it return `index_source_not_covered`. Refreshing an artifact in its
registered path takes effect on the next lookup. Registering a new linked
checkout requires a registry update and reload.

### Python

Use the qualified Pyrefly 1.2.0 profile with lazy-blocking indexing and one
thread. The broker admits every saved `.py` and `.pyi` file before querying,
including unopened reverse dependents. Restricting `source_extensions` narrows
which files may be queried, not which language files contribute to the project.
The inventory limits still include non-Python files. This is bounded local
project navigation; imports outside the registered project do not expand its
returned location scope.

### TypeScript and JavaScript

Register the canonical Node executable, the pinned language server's real
`lib/cli.mjs` entry, and its pinned TypeScript `lib/tsserver.js`. Do not register
an npm launcher symlink or rely on workspace/PATH TypeScript selection. The
JavaScript files must be canonical regular files outside the registered root;
they do not need executable permission. Keep the complete Node/server/TypeScript
installation immutable until restarting the broker.

The root must contain both `package.json` and either `tsconfig.json` or
`jsconfig.json`. A small self-contained TypeScript project can use this root
`package.json`:

```json
{"private":true,"type":"module"}
```

and `tsconfig.json`:

```json
{"compilerOptions":{"strict":true},"include":["src/**/*.ts"]}
```

Imports, package metadata, and configuration must resolve to saved inputs
inside the registered root. Configuration inheritance must stay in that
inventory. Project references, nonempty `compilerOptions.plugins` (including
inherited or nested plugins), unsupported resolution settings, and unresolved
external dependencies are rejected. The pinned TypeScript parser inspects
source/configuration as data. JSDoc import forms, JSX import-source/runtime
pragmas, dynamic imports that cannot
be resolved statically, declaration maps and source-map redirects are rejected.
Conditional/pattern package mappings, package imports and `typesVersions` are
also outside this profile. Triple-slash inputs must resolve inside the saved
inventory or the pinned standard-library runtime. A
broker-controlled helper uses the registered Node and TypeScript runtime;
repository JavaScript is not evaluated. The server receives no plugins,
disables automatic typing acquisition, and uses the registered semantic
tsserver. No npm scripts or type installation run during navigation.

Ancestor `node_modules` lookup candidates must be absent. The adapter checks
these negative inputs before and after each query; the explicit root package
and config stop parent discovery. Creating an outside lookup input makes the
profile unavailable and retires the server; removing it requires a fresh server
before navigation resumes. Arbitrary external mutable npm packages are
unsupported. A bounded
in-root dependency still counts toward inventory limits, including its package
metadata. The only external project inputs admitted by this profile are the
operator-pinned TypeScript library files. Keep the runtime and its ancestor
module directories immutable until broker restart.

The worker admits saved TS/TSX/JS/JSX and module variants, then checks semantic
project membership for every admitted source before returning locations.
Extension admission alone does not establish feature qualification; consult the
acceptance evidence for the exact tested matrix. Pinned worker tests exercise
`.ts`, `.js` import/use, `.tsx` declarations/use, and `.d.ts` declarations. They
do not establish JSX-element semantics or a separate
`.jsx`/`.mts`/`.cts`/`.mjs`/`.cjs` runtime matrix.

### Rust

Register both the standalone rust-analyzer binary and a canonical real `rustc`.
The supported automatic model is a bounded standalone Cargo package with no
dependencies. A minimal root `Cargo.toml` is:

```toml
[package]
name = "navigation-example"
version = "0.1.0"
edition = "2021"
```

Use saved `src/lib.rs` and/or `src/main.rs` and ordinary local `mod` files.
The broker parses the manifest as data and synthesizes a local crate graph,
including the binary-to-library edge. It rejects Cargo workspaces/inheritance,
registry/git/path dependencies, features/required-features, proc-macro libraries,
and unsupported target contexts. Additional auto-discovered binaries, tests,
examples, or benches can make a package unsupported; see the acceptance evidence
for qualified target layouts.

For an explicit local multi-crate graph, save `rust-project.json` at the root:

```json
{"crates":[{"root_module":"src/lib.rs","edition":"2021","deps":[],"is_workspace_member":true}]}
```

A binary crate can use `src/main.rs`. List every local crate and express graph
edges with dependency entries such as `{"crate":0,"name":"local_library"}`.
Every crate root and all transitive mutable inputs must be saved inside the
registered workspace. If both models exist, `rust-project.json` takes precedence;
there is no implicit Cargo merge. The graph schema accepts root modules,
editions, dependencies by crate index, optional display names/cfg values, and
`is_workspace_member: true`. External roots, sysroot/target overrides, build
metadata, arbitrary environment variables, proc-macro dylibs, runnables, and
unknown fields are rejected.

Source closure follows ordinary local modules. Missing/ambiguous module files,
`#[path]`, `#[cfg_attr]`, includes, environment macros, and macro tokens that
could generate modules are unsupported. Custom `macro_rules` definitions are
also unsupported. A source file is limited to 65,536 syntax tokens, 32 nested
token groups and 64 uninterrupted sibling tokens; deeper syntax is rejected.
Conditional out-of-line modules need
supported explicit cfg handling; an unopened or orphan source file does not
become a graph member just because its text was admitted. Orphans and `build.rs`
cannot be queried. All inventoried files still contribute to freshness.

The worker supplies its validated graph inline and disables sysroot discovery,
build scripts, proc macros, and check/check-on-save commands. The server's reload
queue is enabled only to load this fixed inline graph; manifest discovery,
detached files and discovery commands are absent. Explicit graph cfg values
control test-module membership, with automatic test cfg injection disabled.
It invokes neither Cargo metadata nor repository build/check commands. Repository
`rust-analyzer.toml`/`.rust-analyzer.toml` settings are rejected; private user
configuration directories and a clean environment prevent inherited toolchain,
wrapper, and user settings from selecting commands. The pinned compiler performs
fixed version/target introspection.
Both analyzer thread pools are capped at two threads so two workers and compiler
helpers fit the 64-task budget. Compiler crash reports go to the private child
temporary directory instead of creating saved project inputs.
Navigation covers the supported local graph;
standard-library/external dependency semantics, generated code, and proc-macro
expansion are outside this profile. It does not qualify a dependency-heavy Cargo
workspace such as Codex. The readiness barrier verifies admitted text, server
health and quiescence before navigation, and discards results if indexing races
with the request. The successful text check is reused only within one saved
generation; every warm query still needs a fresh readiness permit.

### Swift on macOS (Fujikage)

Use a release build of `codex-nas-lsp` and an owner-only registry. The broker
listens at `/private/tmp/codex-daemon-$(id -u)/semantic-navigation.sock`. Start
a fresh Codex app-server after installing the broker so ordinary terminal
sessions can discover the socket.

Register the canonical checkout as `fujikage-apple` in
`[[indexed_workspaces]]` with `project = "apps/apple"`, `language = "swift"`,
and a private `database` path outside the checkout. Set `inputs` to the
checkout-relative paths for:

- `apps/apple/Sources`, `apps/apple/Tests`, `apps/apple/Resources`,
  `apps/apple/Config` (including optional local settings), and `apps/apple/project.yml`.
- The Xcode `project.pbxproj`, shared `Fujikage.xcscheme`, and
  `project.xcworkspace/xcshareddata/swiftpm/Package.resolved`, all under
  `apps/apple/Fujikage.xcodeproj`.
- `Info.plist` and `ios-arm64_x86_64-simulator/Headers` under
  `apps/apple/Vendor/CameraProtocolFFI/CameraProtocolFFI.xcframework`.
- `image-import-passthrough.json` and
  `image-import-passthrough-acceptance-sequences.json` under
  `packages/usb-transport/fixtures/transaction`.

Refresh in a new owner-only build directory outside the checkout. Use an
unchanged candidate registry under the reserved socket directory, with a
separate socket (`$candidate_socket`) and database path. In the Bash example,
`$checkout`, `$config`, `$broker`, `$build`, and `$candidate` are canonical paths. The build directory
starts empty and the candidate database does not exist. Use your pinned
`$source_packages` cache.

```bash
args=(--checkout "$checkout" --config "$config" --broker "$broker"
      --workspace fujikage-apple --build-dir "$build")
scripts/codex-swift-index-producer capture "${args[@]}"
xcodebuild -project "$checkout/apps/apple/Fujikage.xcodeproj" \
  -scheme Fujikage -destination 'generic/platform=iOS Simulator' \
  -derivedDataPath "$build/DerivedData" \
  -clonedSourcePackagesDirPath "$source_packages" \
  -disableAutomaticPackageResolution -onlyUsePackageVersionsFromResolvedFile \
  CODE_SIGNING_ALLOWED=NO COMPILER_INDEX_STORE_ENABLE=YES build-for-testing
scripts/codex-swift-index-producer index "${args[@]}" \
  --store "$build/DerivedData/Index.noindex/DataStore" --output "$candidate"
```

Check the candidate with `"$broker" --config "$config"` and
`CODEX_SEMANTIC_NAVIGATION_SOCKET="$candidate_socket" codex --no-daemon -C "$checkout"`.
Find the definition of `shouldDisableIdleTimer` at
`apps/apple/Sources/FujikageCore/LiveView/LiveViewIdleTimerPolicy.swift:4:24`
and references in `apps/apple/Tests/FujikageCoreTests/LiveViewIdleTimerPolicyTests.swift`.
After verification, atomically rename the sealed database over the registered
path on the same filesystem. Retain the previous generation for rollback.
Replacing the database alone needs no broker restart.

The selected scheme defines Swift coverage. References and empty definition
results carry `index_scope_partial`. Saved source or registered build-input
edits return `stale` until refresh. Lookups run without compiling sources.
Register each linked worktree and build its own generation.

## Dedicated Linux user service

Build the broker from the same reviewed source as the Codex client. Use a
release build for the service. Managed index lookups hash the saved inputs
before and after reading the index, so unoptimized builds can add seconds to
each lookup.

```bash
# In your isolated source worktree:
eval "$(codex-worktree env "$PWD")"
(cd codex-rs && cargo build --locked --release -p codex-nas-lsp --bin codex-nas-lsp)
install -Dm755 "$CARGO_TARGET_DIR/release/codex-nas-lsp" \
  "$HOME/.local/libexec/codex-nas-lsp"
```

The broker requires Linux cgroup v2 with finite `memory.max` and `pids.max` in
its **own** cgroup. Merely having finite limits on a parent or monitoring RSS
does not satisfy this check. The values must be positive and no greater than
the registry's `memory_max_bytes` and `pids_max`; otherwise navigation returns
`resource_limit_unavailable`. A dedicated systemd user service gives the broker
and its language-server descendants one bounded cgroup.

After provisioning the executable, servers, and registry, launch a dedicated
transient **user service** with absolute canonical paths:

```bash
nav_broker="$(realpath "$HOME/.local/libexec/codex-nas-lsp")"
systemd-run --user --collect --unit=codex-nas-lsp.service \
  -p Type=exec -p MemoryMax=1G -p TasksMax=64 \
  -p KillMode=control-group -p TimeoutStopSec=10 -p UMask=0077 \
  "$nav_broker" --config "$nav_dir/navigation.toml"
systemctl --user status codex-nas-lsp.service --no-pager
journalctl --user -u codex-nas-lsp.service -n 50 --no-pager
```

This uses the transient service mechanism exercised by acceptance. The attempted
`--scope` migration failed on the qualification host; use a service instead.
The startup command's success establishes launch, not successful navigation;
check the unit/log and run a supported saved-file query. Choose an unused unit
name if `codex-nas-lsp.service` already exists. Never start another broker on an
occupied endpoint. The broker owns socket locking and stale-socket recovery;
do not delete a socket to force startup.

Keep the shared `/tmp` view: `PrivateTmp=yes` would put the socket in a different
namespace from the Codex client. Stop with
`systemctl --user stop codex-nas-lsp.service`. After changing the registry, stop
and relaunch the service with the command above; there is no hot reload.

This transient unit is not enabled at boot. `/tmp` may also be cleared at boot;
keep a private persistent registry copy and provision its reserved-directory
copy before any later start. Persistent service installation and user-manager
lifetime are separate operator choices. These instructions do not activate a
service or update an installed Codex build as part of source delivery.

## Exposing the model tool

The native extension snapshots the endpoint when the Codex host initializes.
It exposes `semantic_navigation` when the default socket exists, or when
`CODEX_SEMANTIC_NAVIGATION_SOCKET` explicitly selects a socket in the reserved
directory. For deterministic registration even when the service is down, set
the environment variable before starting a new Codex process:

```bash
export CODEX_SEMANTIC_NAVIGATION_SOCKET="/tmp/codex-daemon-$(id -u)/semantic-navigation.sock"
codex-shake
```

An arbitrary socket outside that directory is rejected. There is no MCP server
entry or model-visible root/command configuration. Starting the broker later
does not add a tool to a host that initialized without an endpoint. Restart the
Codex host to change its endpoint or registration.

The model can call, for example:

```json
{"operation":"definition","path":"src/main.py","line":8,"column":12}
```

Use `"operation":"references"` for references. Lines and columns are 1-based
Unicode characters, not UTF-8 bytes or editor UTF-16 offsets; range ends are
exclusive. Each call has a 10-second native deadline and returns at most 100
locations and 16 KiB of serialized output, or a smaller host/Code Mode budget.
`truncated: true` means the location list is incomplete.

## Availability and fallback

If the service is down, an exposed tool returns a bounded `unavailable` result,
such as `unsafe_or_missing_endpoint` or `broker_unavailable`. It does not start
the daemon, install a server, retry indefinitely, or automatically run `rg`.
Ordinary file search and file reads remain available according to the session's
permissions. The agent chooses those tools when semantic navigation is absent
or unavailable, for example `rg -n 'symbol_name' src` followed by reading the
matching files. Text matches still need inspection to identify the right symbol.

| Result | Interpretation and next step |
| --- | --- |
| `ok`, no locations, `truncated: false` | The qualified server returned no matching locations in the supported project scope. |
| `ok`, `index_scope_partial` | A managed Rust reference result or empty definition result covers the indexed scope. Use search and file reads for the rest of the workspace. |
| `indexing` or `stale` | Readiness or saved-generation validation did not complete; do not treat this as an empty answer. |
| `busy` | A query, connection, queue, or resource-pressure limit prevented admission. |
| `timeout` or `cancelled` | The operation did not complete; there is no complete location result. |
| `unavailable` | Check the reason, registry, server installation, workspace bounds, and service cgroup; use normal search/read tools as needed. |
| `invalid_request` | Check the registered-root-relative path, language extension, and 1-based position. |

For qualification and the distinction between executor tests and an interactive
model session, see the [acceptance evidence](../.codex/design/nas-lsp-acceptance.md).

## Broker metrics

To collect metrics, add an absolute Prometheus textfile path to the broker's
service command, for example
`--metrics-file /var/lib/node_exporter/textfile_collector/codex-semantic-navigation.prom`.
The service user needs write access to the collector directory. Keep that
directory outside registered roots so snapshot publication cannot invalidate
worker indexes. The broker publishes atomically after listening and every
15 seconds. A write failure
leaves navigation available. Use the heartbeat timestamp to detect a stale
snapshot, allowing for your scrape interval.

Add `--synthetic-workspace <registered-id>` for each dedicated canary root.
Lookups in these roots have `traffic="synthetic"`. Other registered roots
have `traffic="operator"`. A request without a matching root has
`traffic="unknown"` and `language="unknown"`.

| Metric | Meaning |
| --- | --- |
| `codex_semantic_navigation_broker_heartbeat_timestamp_seconds` | Unix time of the published snapshot |
| `codex_semantic_navigation_broker_active_workers` | Worker slots with a language-server PID |
| `codex_semantic_navigation_broker_resource_limits_valid` | Whether the broker's cgroup limits passed validation |
| `codex_semantic_navigation_lookups_total` | Decoded broker requests by traffic, language, operation, status, and bounded reason |
| `codex_semantic_navigation_lookup_duration_seconds` | Histogram by traffic, language, and operation for broker responses with status `ok` |

The latency covers broker processing after request decoding, including queue
time and worker startup. Both Direct and Code Mode use this broker boundary.
Client errors before connection and connections rejected before decoding fall
outside the counters. Counters reset when the broker restarts. An `ok` result
can be empty or truncated. Canary checks against expected locations are the
separate measure of lookup correctness. The broker metrics contain no paths,
workspace IDs, symbols, or source contents.

## Compare navigation on and off

Use `scripts/codex-navigation-trial start` to opt a local `codex exec` task into
random assignment. The launcher chooses once with equal probability when it
starts the root thread. The root and its descendants use the same embedded
Codex host, so they share the assigned tool catalog. Continue the same thread
with `codex-navigation-trial resume <trial-id>` to retain its arm. Use ordinary
Codex launches for everyday work. The launcher supports Git-linked worktrees
as the working directory, using the same broker registration and exact saved
input requirements as other Codex launches.

```bash
scripts/codex-navigation-trial start --cwd "$checkout" --prompt-file "$prompt"
scripts/codex-navigation-trial resume "$trial_id" --prompt-file "$followup"
scripts/codex-navigation-trial pair --cwd "$checkout" --prompt-file "$prompt"
```

The on arm uses the current owner-only broker socket, with `--socket` available
for a private fixture. Check the checkout's broker binding before enrolling its
tasks. The off arm starts an embedded host with the extension omitted. `start`
uses a read-only sandbox by default and also accepts `--sandbox workspace-write`.
`pair` runs two fresh read-only roots in randomly chosen order from the same
clean Git checkout and forwards identical prompt bytes to both. Prepare warm or
cold broker and file-cache conditions according to the [operator-value plan](https://github.com/epsalmond/management-plane/blob/main/docs/codex-semantic-navigation.md#measuring-operator-value).
Keep paired and randomized trials separate. Use a neutral prompt for an
adoption or usefulness measurement.

The launcher prints a private receipt path and trial ID. It keeps CLI JSON
output and opt-in metadata traces in an owner-only directory under
`${XDG_STATE_HOME:-$HOME/.local/state}/codex/navigation-trials`. Each execution
records wall time from CLI launch through process exit. Follow-up executions
are recorded separately, with the assigned arm preserved and idle time between
executions excluded. The receipt records the actual worktree, common Git
directory, source revision, and whether Git reported changes.

Tool use comes from native receipts for attempted direct and nested Code Mode
calls to `functions.semantic_navigation`. Usage sums provider-reported
incremental response records for the observed root session and descendants.
The export separates uncached input, cached input, cache writes, and output.
Complete coverage requires agreement between those records, the usage trace,
and each turn's independent sampling count. Missing evidence, retries, or
startup traffic with unaccounted usage mark coverage partial or unavailable.
Only complete usage enters exported token comparisons. A CLI completion shows that
the task ended. Score the final answer separately against its expected result
and record the initial task's grade with `grade <trial-id> correct` or
`grade <trial-id> incorrect`.

On NAS, to publish aggregate counts alongside broker health, use the same
trial-state directory for all launches and set:

```bash
export CODEX_NAVIGATION_TRIAL_METRICS_FILE=/var/lib/node_exporter/textfile_collector/codex-semantic-navigation-trial.prom
scripts/codex-navigation-trial metrics
```

The launcher updates the snapshot at assignment and completion, and when a
grade is recorded. `metrics` also refreshes the snapshot during quiet periods.
The snapshot contains only fixed arm, cohort, execution phase, completion,
coverage, grade, and tool-source labels. Keep the private receipts for paired
scoring and audit. They contain paths and session identifiers and should stay
local.
