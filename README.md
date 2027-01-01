# crucible-vault

A Rust Obsidian-Flavored-Markdown vault app that replaces Obsidian and the [Crucible](https://github.com/dulrich/obsidian-crucible) plugin for one vault at a fraction of the memory footprint. It is a headless core daemon (`cv`: the vault index, the only writer, the action runner, a durable queue and `obsidian://` intake) plus an editor GUI client (`cvault-editor`). The Obsidian Web Clipper stays the capture path: clips arrive through `obsidian://` and the daemon files them, with or without the editor open.

Design decisions are recorded in `docs/decisions.md`; the newsletter Maildir intake is described in `docs/mail-intake.md`.

## Build

The OFM parser is a path dependency, so clone it as a sibling of this checkout (the semantic-search crate, `semsearch`, is a git dependency pinned to a release tag and is fetched by cargo):

```bash
git clone https://github.com/dulrich/crucible-tui
git clone https://github.com/dulrich/crucible-vault
cd crucible-vault
cargo build --workspace --release
```

The expected layout is `../crucible-tui/crates/ofm` next to this directory. The editor builds with the wgpu GPU renderer by default (the `gpu` feature); set `WGPU_BACKEND` or `ICED_BACKEND` to pick a backend, or build the software renderer with `cargo install --path crates/editor --no-default-features --features cpu`.

## Install and configure

`./install.sh` builds, installs the binaries, applies pending data migrations and restarts the daemon (and closes and relaunches the editor). The vault defaults to `~/vault`; override it with `CV_VAULT=/path/to/vault`. Configuration is a set of TOML files in `<vault>/_custom/crucible-vault/`, hot-reloaded by the daemon; Ctrl+, opens the editor Settings tab, which edits them in place (comments kept). `editor.toml` holds editor prefs and hotkeys. Annotated examples are in `config/examples/` (actions, agents, captures, kinds, pipelines, providers, schedules, sources, vault); example view definitions and notes are in `config/examples/views/` and `config/examples/notes/`.

### Recommended fonts

The editor bundles only its icon font and takes the rest from the system. Restart it after installing a font.

- Inter (Debian `fonts-inter`): the interface and reading font, requested by name; without it the text falls back to another sans-serif.
- Noto Color Emoji (Debian `fonts-noto-color-emoji`): emoji in notes and views, for example the 🔒 in the Access column of the intake and reading-list views, and the 🌐 there for a public post of which the feed has only a teaser.
- Symbola (Debian `fonts-symbola`), optional: rarer symbols in notes that neither of the others has.

### Suggested vault structure

Every folder below is a documented default and can be changed in config; nothing requires you to use these names.

- `daily/day/` and `daily/month/`: period folders for daily and monthly notes (`[periods.*]` in `captures.toml`).
- `Clippings/`: the inbox where the Web Clipper drops new notes (the configured inbox).
- `_x_metadata/`, `_yt_metadata/`, `_blog_metadata/`: tracker and metadata folders (`metadata_root` in `pipelines.toml`).
- `_raw_transcript/`: the original of a transcript note, kept before it is refined (`[structure] raw_transcript_folder` in `vault.toml`).
- `_custom/`: your config, templates and prompts; `_custom/crucible-vault/` holds the daemon config.
- `.trash/`: the soft-delete folder, matching Obsidian (`[trash]` in `vault.toml`).
- `_crucible/`: the app's own folder, for example review notes in `_crucible/reviews` (`[structure] app_folder`).
- A shared exclude list (`[structure] exclude`) that duplicate detection, link scans and similar steps all read.

### Data migrations

A change that needs a live-config or state edit ships as a migration script. `install.sh` applies your own data migrations from `${CV_MIGRATIONS_DIR:-deploy/migrations/local}`; the contract is in `deploy/migrations/README.md` (idempotent, anchored edits, append-only numbering, a ledger keyed by migration id). The migration layout and `CV_MIGRATIONS_DIR` land with the publication release.

### systemd

The daemon runs as a systemd user service. An example user unit will live under `deploy/examples/`; adapt the paths and environment to your machine.

### obsidian:// links

`./install.sh`, run in a terminal on a host with the editor and `xdg-mime`, asks whether `cv` should open `obsidian://` links, which is how the Web Clipper hands over a clip. It asks only when `cv` does not have them yet, and a "no" is remembered in the state directory (`no-obsidian-links`; delete the file to be asked again).

### A second host (replica)

`./install.sh --first-install --replica <ssh-alias>` sets up a host whose vault is synced with a hub's through git; it reads tracker, intake and search data from the hub's daemon over a forwarded socket. The hub's `authorized_keys` has to allow port forwarding for the replica's key: with `no-port-forwarding` or `restrict` on it the vault still syncs, but `cv status` on the replica says `hub: unreachable`.

### Optional CDE integration

If the `crucible` CLI of the [Crucible Dev Env (CDE)](https://github.com/dulrich/crucible-dev-env) compositor is on `PATH`, `install.sh` uses it to close and relaunch the editor around a deploy. When the CLI is absent those hooks are a no-op.

## Licence

MIT, see `LICENSE`. The bundled Lucide icon font (`crates/editor/assets/lucide/`) is under the ISC licence, see the `LICENSE` beside it.
