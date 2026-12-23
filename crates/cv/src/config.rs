//! Environment → [`Config`] resolution (plan `v0-core-daemon` → Public Interfaces "Env vars").
//!
//! Every lookup goes through a caller-supplied closure so tests never mutate the process env.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use cv_protocol::{Automation, Role};

/// Default clipboard command in a Wayland session (`WAYLAND_DISPLAY` set; plan decision
/// "wl-paste"); split on whitespace, never a shell.
pub const DEFAULT_CLIPBOARD_CMD: &str = "wl-paste --no-newline";

/// Default clipboard command outside Wayland (an X11 session; plan cut-over-now WP-2 found
/// the host on X11, where `wl-paste` cannot read the clipboard).
pub const DEFAULT_CLIPBOARD_CMD_X11: &str = "xclip -o -selection clipboard";

/// The vault root when `CV_VAULT` is unset: `~/vault`, i.e. this directory under `$HOME` (plan
/// public-release WP-2, C#11; the configured vault is the one the daemon writes, D24).
pub const DEFAULT_VAULT: &str = "vault";

/// Resolved daemon/CLI configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// `CV_VAULT`: the vault root (default `$HOME/`[`DEFAULT_VAULT`]).
    pub vault: PathBuf,
    /// `CV_STATE_DB`.
    pub state_db: PathBuf,
    /// `CV_SEARCH_DB`: the `semsearch` index (default `search.db` beside `state.db`; plan
    /// semsearch-crate WP-3).
    pub search_db: PathBuf,
    /// `CV_INDEX_DB`: a base path that never exists as a file (cv-index generations).
    pub index_db: PathBuf,
    /// `CV_CONFIG_DIR`.
    pub config_dir: PathBuf,
    /// `CV_SOCKET`.
    pub socket: PathBuf,
    /// `CV_OPEN_CMD`: optional program run with the absolute note path on an unclaimed
    /// `obsidian://open` (never through a shell). The daemon spawns it, so it inherits the
    /// hardened `crucible-vault.service` sandbox (read-only home except the vault/state dirs,
    /// `NoNewPrivileges`, syscall filter): no writes elsewhere, no setuid helpers. Before setting
    /// it, probe the program under the unit's properties (`systemd-run --user -p …`), or point it
    /// at a launcher that hands off outside the daemon (`systemd-run --user`, D-Bus).
    pub open_cmd: Option<PathBuf>,
    /// `CV_CLIPBOARD_CMD`: program + whitespace-separated args (default [`DEFAULT_CLIPBOARD_CMD`]
    /// when `WAYLAND_DISPLAY` is set, else [`DEFAULT_CLIPBOARD_CMD_X11`]).
    pub clipboard_cmd: Vec<String>,
    /// `CV_LINK_WRITE_ROOTS`: `:`-separated absolute roots outside the vault that a live write
    /// through a symlinked note may land under (plan editor-cutover-blockers WP-1, audit B1).
    /// Unset or empty means none.
    pub link_write_roots: Vec<PathBuf>,
    /// `XDG_DATA_HOME` (default `$HOME/.local/share`): the system trash is `<data_home>/Trash` (plan
    /// tidiness-trash-orphans WP-1; used only when `vault.toml` `[trash] location = "system"`).
    /// `None` when neither is set (a `system` location then falls back to the vault `.trash/`).
    pub data_home: Option<PathBuf>,
    /// `CV_AUTOMATION`: `on` (default) or `off`. Off: the daemon starts no run on its own (no
    /// scheduler, event starters, mail watch, start-up sweep or reload re-match); queued,
    /// interrupted and client-requested jobs still run.
    pub automation: Automation,
    /// `CV_ROLE`: `hub` (default) or `replica`. A replica has `automation` off and refuses
    /// hub-only work.
    pub role: Role,
    /// `CV_HUB_SOCKET`: on a replica, the absolute path of the forwarded socket of the hub's
    /// daemon. `None` when unset (the hub then counts as unreachable) and always on a hub, where
    /// it is not read.
    pub hub_socket: Option<PathBuf>,
}

impl Config {
    /// Resolves from the real process environment.
    pub fn from_env() -> Result<Self> {
        // `resolve` sees a non-UTF-8 value as unset, which would silently mean `on`.
        if let Err(std::env::VarError::NotUnicode(v)) = std::env::var("CV_AUTOMATION") {
            bail!("CV_AUTOMATION must be `on` or `off`, got {v:?}");
        }
        if let Err(std::env::VarError::NotUnicode(v)) = std::env::var("CV_ROLE") {
            bail!("CV_ROLE must be `hub` or `replica`, got {v:?}");
        }
        let config = Self::resolve(|k| std::env::var(k).ok())?;
        if config.role == Role::Replica
            && let Err(std::env::VarError::NotUnicode(v)) = std::env::var("CV_HUB_SOCKET")
        {
            bail!("CV_HUB_SOCKET must be an absolute path in UTF-8, got {v:?}");
        }
        Ok(config)
    }

    /// Resolves from `lookup` (empty values count as unset).
    pub fn resolve(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let get = |k: &str| lookup(k).filter(|v| !v.is_empty());
        let home = || -> Result<PathBuf> {
            get("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("HOME is not set"))
        };
        let xdg = |var: &str, fallback: &str| -> Result<PathBuf> {
            match get(var) {
                Some(v) => Ok(PathBuf::from(v)),
                None => Ok(home()?.join(fallback)),
            }
        };
        let vault = match get("CV_VAULT") {
            Some(v) => PathBuf::from(v),
            None => home()?.join(DEFAULT_VAULT),
        };
        let state_dir = || -> Result<PathBuf> {
            Ok(xdg("XDG_STATE_HOME", ".local/state")?.join("crucible-vault"))
        };
        let state_db = match get("CV_STATE_DB") {
            Some(v) => PathBuf::from(v),
            None => state_dir()?.join("state.db"),
        };
        let search_db = match get("CV_SEARCH_DB") {
            Some(v) => PathBuf::from(v),
            None => state_dir()?.join("search.db"),
        };
        let index_db = match get("CV_INDEX_DB") {
            Some(v) => PathBuf::from(v),
            None => xdg("XDG_CACHE_HOME", ".cache")?
                .join("crucible-vault")
                .join("index.db"),
        };
        // D4: the config dir is `<vault>/_custom/crucible-vault/` unless overridden.
        let config_dir = get("CV_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| vault.join("_custom").join("crucible-vault"));
        let socket = match (get("CV_SOCKET"), get("XDG_RUNTIME_DIR")) {
            (Some(v), _) => PathBuf::from(v),
            (None, Some(rt)) => PathBuf::from(rt).join("crucible-vault").join("daemon.sock"),
            (None, None) => bail!("neither CV_SOCKET nor XDG_RUNTIME_DIR is set"),
        };
        let clipboard_cmd: Vec<String> = get("CV_CLIPBOARD_CMD")
            .unwrap_or_else(|| {
                if get("WAYLAND_DISPLAY").is_some() {
                    DEFAULT_CLIPBOARD_CMD
                } else {
                    DEFAULT_CLIPBOARD_CMD_X11
                }
                .to_owned()
            })
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        if clipboard_cmd.is_empty() {
            bail!("CV_CLIPBOARD_CMD is blank");
        }
        let mut link_write_roots = Vec::new();
        for part in get("CV_LINK_WRITE_ROOTS").unwrap_or_default().split(':') {
            if part.is_empty() {
                continue;
            }
            let p = PathBuf::from(part);
            if !p.is_absolute() {
                bail!("CV_LINK_WRITE_ROOTS entries must be absolute paths, got {part:?}");
            }
            link_write_roots.push(p);
        }
        let role = parse_role(get("CV_ROLE").as_deref())?;
        let written = get("CV_AUTOMATION");
        let mut automation = parse_automation(written.as_deref())?;
        if role == Role::Replica {
            if written.is_some() && automation == Automation::On {
                bail!("CV_ROLE=replica contradicts CV_AUTOMATION=on: a replica starts no run");
            }
            automation = Automation::Off;
        }
        let hub_socket = match (role, get("CV_HUB_SOCKET").map(PathBuf::from)) {
            (Role::Replica, Some(p)) if !p.is_absolute() => {
                bail!("CV_HUB_SOCKET must be an absolute path, got {p:?}")
            }
            (Role::Replica, p) => p,
            (Role::Hub, _) => None,
        };
        Ok(Self {
            vault,
            state_db,
            search_db,
            index_db,
            config_dir,
            socket,
            open_cmd: get("CV_OPEN_CMD").map(PathBuf::from),
            clipboard_cmd,
            link_write_roots,
            data_home: xdg("XDG_DATA_HOME", ".local/share").ok(),
            automation,
            role,
            hub_socket,
        })
    }

    /// The `cv uri` spool directory: `<dir of CV_STATE_DB>/uri-spool`.
    pub fn spool_dir(&self) -> PathBuf {
        parent_dir(&self.state_db).join("uri-spool")
    }

    /// Directory holding `state.db`.
    pub fn state_dir(&self) -> PathBuf {
        parent_dir(&self.state_db)
    }

    /// Directory holding the index generations.
    pub fn index_dir(&self) -> PathBuf {
        parent_dir(&self.index_db)
    }

    /// Directory holding the socket.
    pub fn socket_dir(&self) -> PathBuf {
        parent_dir(&self.socket)
    }

    /// Creates the state, index, socket (mode 0700) and config dirs.
    pub fn create_dirs(&self) -> Result<()> {
        for d in [self.state_dir(), self.index_dir(), self.config_dir.clone()] {
            std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
        }
        let sock = self.socket_dir();
        if !sock.exists() {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&sock)
                .with_context(|| format!("creating {}", sock.display()))?;
        }
        Ok(())
    }
}

/// `CV_AUTOMATION` (`None` = unset or empty): exactly `on` or `off`.
fn parse_automation(value: Option<&str>) -> Result<Automation> {
    match value {
        None | Some("on") => Ok(Automation::On),
        Some("off") => Ok(Automation::Off),
        Some(v) => bail!("CV_AUTOMATION must be `on` or `off`, got {v:?}"),
    }
}

/// `CV_ROLE` (`None` = unset or empty): exactly `hub` or `replica`.
fn parse_role(value: Option<&str>) -> Result<Role> {
    match value {
        None | Some("hub") => Ok(Role::Hub),
        Some("replica") => Ok(Role::Replica),
        Some(v) => bail!("CV_ROLE must be `hub` or `replica`, got {v:?}"),
    }
}

fn parent_dir(p: &Path) -> PathBuf {
    match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn clipboard_default_follows_session_type() {
        let base = [("HOME", "/h"), ("XDG_RUNTIME_DIR", "/run/u")];
        let wayland =
            Config::resolve(env(&[base[0], base[1], ("WAYLAND_DISPLAY", "wayland-0")])).unwrap();
        assert_eq!(wayland.clipboard_cmd, vec!["wl-paste", "--no-newline"]);
        let x11 = Config::resolve(env(&[base[0], base[1], ("DISPLAY", ":0")])).unwrap();
        assert_eq!(
            x11.clipboard_cmd,
            vec!["xclip", "-o", "-selection", "clipboard"]
        );
        let explicit = Config::resolve(env(&[
            base[0],
            base[1],
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("CV_CLIPBOARD_CMD", "xsel -ob"),
        ]))
        .unwrap();
        assert_eq!(explicit.clipboard_cmd, vec!["xsel", "-ob"]);
    }

    #[test]
    fn defaults_follow_xdg_and_home() {
        let c = Config::resolve(env(&[("HOME", "/h"), ("XDG_RUNTIME_DIR", "/run/u")])).unwrap();
        assert_eq!(c.vault, PathBuf::from("/h/vault"));
        assert_eq!(
            c.state_db,
            PathBuf::from("/h/.local/state/crucible-vault/state.db")
        );
        assert_eq!(
            c.index_db,
            PathBuf::from("/h/.cache/crucible-vault/index.db")
        );
        assert_eq!(
            c.config_dir,
            PathBuf::from("/h/vault/_custom/crucible-vault")
        );
        assert_eq!(c.socket, PathBuf::from("/run/u/crucible-vault/daemon.sock"));
        assert_eq!(
            c.clipboard_cmd,
            vec!["xclip", "-o", "-selection", "clipboard"]
        );
        assert_eq!(
            c.spool_dir(),
            PathBuf::from("/h/.local/state/crucible-vault/uri-spool")
        );
        assert!(c.open_cmd.is_none());
        assert!(c.link_write_roots.is_empty());
    }

    #[test]
    fn link_write_roots_parse_and_refuse_relative() {
        let base = [("HOME", "/h"), ("CV_SOCKET", "/s")];
        let c = Config::resolve(env(&[
            base[0],
            base[1],
            ("CV_LINK_WRITE_ROOTS", "/a/b::/c"),
        ]))
        .unwrap();
        assert_eq!(
            c.link_write_roots,
            vec![PathBuf::from("/a/b"), PathBuf::from("/c")]
        );
        let empty = Config::resolve(env(&[base[0], base[1], ("CV_LINK_WRITE_ROOTS", "")])).unwrap();
        assert!(empty.link_write_roots.is_empty());
        let rel = Config::resolve(env(&[
            base[0],
            base[1],
            ("CV_LINK_WRITE_ROOTS", "/a:rel/x"),
        ]));
        assert!(rel.unwrap_err().to_string().contains("absolute"));
    }

    #[test]
    fn xdg_overrides_and_explicit_vars() {
        let c = Config::resolve(env(&[
            ("HOME", "/h"),
            ("XDG_STATE_HOME", "/s"),
            ("XDG_CACHE_HOME", "/c"),
            ("CV_SOCKET", "/sock/d.sock"),
            ("CV_VAULT", "/v"),
            ("CV_OPEN_CMD", "/bin/ed"),
        ]))
        .unwrap();
        assert_eq!(c.vault, PathBuf::from("/v"));
        assert_eq!(c.state_db, PathBuf::from("/s/crucible-vault/state.db"));
        assert_eq!(c.search_db, PathBuf::from("/s/crucible-vault/search.db"));
        assert_eq!(c.index_db, PathBuf::from("/c/crucible-vault/index.db"));
        assert_eq!(c.socket, PathBuf::from("/sock/d.sock"));
        assert_eq!(c.open_cmd, Some(PathBuf::from("/bin/ed")));
    }

    #[test]
    fn config_dir_defaults_into_the_vault_unless_overridden() {
        let base = [("HOME", "/h"), ("CV_SOCKET", "/s"), ("CV_VAULT", "/v")];
        let c = Config::resolve(env(&base)).unwrap();
        assert_eq!(c.config_dir, PathBuf::from("/v/_custom/crucible-vault"));
        let o =
            Config::resolve(env(&[base[0], base[1], base[2], ("CV_CONFIG_DIR", "/o")])).unwrap();
        assert_eq!(o.config_dir, PathBuf::from("/o"));
    }

    #[test]
    fn automation_is_exactly_on_or_off() {
        let resolve = |value: Option<&str>| {
            let mut pairs = vec![("HOME", "/h"), ("CV_SOCKET", "/s")];
            pairs.extend(value.map(|v| ("CV_AUTOMATION", v)));
            Config::resolve(env(&pairs)).map(|c| c.automation)
        };
        assert_eq!(resolve(None).unwrap(), Automation::On);
        assert_eq!(resolve(Some("")).unwrap(), Automation::On);
        assert_eq!(resolve(Some("on")).unwrap(), Automation::On);
        assert_eq!(resolve(Some("off")).unwrap(), Automation::Off);
        for bad in ["OFF", "On", "0", "false", " off", "off\n"] {
            let e = resolve(Some(bad)).unwrap_err().to_string();
            assert!(
                e.contains("CV_AUTOMATION") && e.contains(&format!("{bad:?}")),
                "{e}"
            );
        }
    }

    #[test]
    fn hub_socket_is_absolute_and_read_on_a_replica_only() {
        let resolve = |pairs: &[(&str, &str)]| {
            let mut all = vec![("HOME", "/h"), ("CV_SOCKET", "/s")];
            all.extend_from_slice(pairs);
            Config::resolve(env(&all)).map(|c| c.hub_socket)
        };
        let replica = ("CV_ROLE", "replica");
        assert_eq!(resolve(&[replica]).unwrap(), None);
        assert_eq!(resolve(&[replica, ("CV_HUB_SOCKET", "")]).unwrap(), None);
        assert_eq!(
            resolve(&[replica, ("CV_HUB_SOCKET", "/run/hub.sock")]).unwrap(),
            Some(PathBuf::from("/run/hub.sock"))
        );
        for bad in ["hub.sock", "./hub.sock", "~/hub.sock", " /hub.sock"] {
            let e = resolve(&[replica, ("CV_HUB_SOCKET", bad)])
                .unwrap_err()
                .to_string();
            assert!(
                e.contains("CV_HUB_SOCKET") && e.contains(&format!("{bad:?}")),
                "{e}"
            );
            for hub in [&[][..], &[("CV_ROLE", "hub")]] {
                let mut pairs = vec![("CV_HUB_SOCKET", bad)];
                pairs.extend_from_slice(hub);
                assert_eq!(resolve(&pairs).unwrap(), None, "not read on a hub");
            }
        }
    }

    #[test]
    fn role_is_exactly_hub_or_replica() {
        let resolve = |pairs: &[(&str, &str)]| {
            let mut all = vec![("HOME", "/h"), ("CV_SOCKET", "/s")];
            all.extend_from_slice(pairs);
            Config::resolve(env(&all)).map(|c| (c.role, c.automation))
        };
        let hub = (Role::Hub, Automation::On);
        assert_eq!(resolve(&[]).unwrap(), hub);
        assert_eq!(resolve(&[("CV_ROLE", "")]).unwrap(), hub);
        assert_eq!(resolve(&[("CV_ROLE", "hub")]).unwrap(), hub);
        assert_eq!(
            resolve(&[("CV_ROLE", "hub"), ("CV_AUTOMATION", "off")]).unwrap(),
            (Role::Hub, Automation::Off)
        );
        let replica = (Role::Replica, Automation::Off);
        for automation in [None, Some(""), Some("off")] {
            let mut pairs = vec![("CV_ROLE", "replica")];
            pairs.extend(automation.map(|v| ("CV_AUTOMATION", v)));
            assert_eq!(resolve(&pairs).unwrap(), replica, "{automation:?}");
        }
        let e = resolve(&[("CV_ROLE", "replica"), ("CV_AUTOMATION", "on")])
            .unwrap_err()
            .to_string();
        assert!(e.contains("CV_ROLE") && e.contains("CV_AUTOMATION"), "{e}");
        let e = resolve(&[("CV_ROLE", "replica"), ("CV_AUTOMATION", "no")])
            .unwrap_err()
            .to_string();
        assert!(e.contains("CV_AUTOMATION") && e.contains("\"no\""), "{e}");
        for bad in ["Hub", "REPLICA", " replica", "replica\n", "primary"] {
            let e = resolve(&[("CV_ROLE", bad)]).unwrap_err().to_string();
            assert!(
                e.contains("CV_ROLE") && e.contains(&format!("{bad:?}")),
                "{e}"
            );
        }
    }

    #[test]
    fn missing_socket_is_an_error() {
        assert!(Config::resolve(env(&[("HOME", "/h")])).is_err());
    }
}
