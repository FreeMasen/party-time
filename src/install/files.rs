//! File work for the installer: templates, the env file, and writes that go
//! under `--root` when staging.

use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::{PermissionsExt, chown},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};

use super::Answers;

const TEMPLATES: &[(&str, &str)] = &[
    (
        "party-time.service",
        include_str!("templates/party-time.service"),
    ),
    ("party-time.env", include_str!("templates/party-time.env")),
    ("party-admin", include_str!("templates/party-admin")),
    ("haproxy.cfg", include_str!("templates/haproxy.cfg")),
    ("nginx.conf", include_str!("templates/nginx.conf")),
    ("apache.conf", include_str!("templates/apache.conf")),
    ("Caddyfile", include_str!("templates/Caddyfile")),
    ("certbot-hook.sh", include_str!("templates/certbot-hook.sh")),
];

pub fn render(name: &str, ctx: &minijinja::Value) -> anyhow::Result<String> {
    let mut env = minijinja::Environment::new();
    env.set_syntax(
        minijinja::syntax::SyntaxConfig::builder()
            .trim_blocks(true)
            .lstrip_blocks(true)
            .keep_trailing_newline(true)
            .build()?,
    );
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    env.set_auto_escape_callback(|_| minijinja::AutoEscape::None);
    for (n, src) in TEMPLATES {
        env.add_template(n, src)?;
    }
    env.get_template(name)?
        .render(ctx)
        .with_context(|| format!("rendering {name}"))
}

/// The values every template can use.
pub fn context(a: &Answers) -> minijinja::Value {
    minijinja::context! {
        prefix => a.prefix.display().to_string(),
        app_dir => a.app_dir.display().to_string(),
        data_dir => a.data_dir.display().to_string(),
        config_dir => a.config_dir.display().to_string(),
        service_user => a.service_user.clone(),
        host => a.host(),
        upstream => a.upstream(),
    }
}

/// `KEY=value` lines, ignoring comments; quotes around values are dropped.
pub fn parse_env(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.starts_with('#') {
                return None;
            }
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(v);
            let v = v
                .strip_prefix('\'')
                .and_then(|v| v.strip_suffix('\''))
                .unwrap_or(v);
            Some((k.trim().to_string(), v.to_string()))
        })
        .collect()
}

/// Sets each key in an env file, keeping every other line. A key's line is
/// replaced where it is (or its commented-out example, if it has no live
/// line); None comments it out; keys not in the file are appended.
pub fn set_env(text: &str, settings: &[(&str, Option<String>)]) -> String {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    let key_of = |l: &str| -> Option<(String, bool)> {
        let t = l.trim_start();
        let (commented, t) = match t.strip_prefix('#') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, t),
        };
        let (k, _) = t.split_once('=')?;
        let k = k.trim();
        (!k.is_empty()
            && k.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
        .then(|| (k.to_string(), commented))
    };
    for (key, value) in settings {
        let live = lines
            .iter()
            .position(|l| key_of(l) == Some((key.to_string(), false)));
        let example = lines
            .iter()
            .position(|l| key_of(l) == Some((key.to_string(), true)));
        match (value, live, example) {
            (Some(v), Some(i), _) | (Some(v), None, Some(i)) => lines[i] = format!("{key}={v}"),
            (Some(v), None, None) => lines.push(format!("{key}={v}")),
            (None, Some(i), _) => lines[i] = format!("#{}", lines[i]),
            (None, None, _) => {}
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn write(path: &Path, bytes: &[u8], mode: u32) -> anyhow::Result<()> {
    let tmp = path.with_extension("party-time-new");
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Where the installer writes: the live system, or under `--root`.
pub struct Target {
    root: Option<PathBuf>,
}

impl Target {
    pub fn new(root: Option<PathBuf>) -> Self {
        Target { root }
    }

    /// `path` on the target (a path under the staging root when staging).
    pub fn at(&self, path: &Path) -> PathBuf {
        match &self.root {
            Some(r) => r.join(path.strip_prefix("/").unwrap_or(path)),
            None => path.to_path_buf(),
        }
    }

    pub fn is_live(&self) -> bool {
        self.root.is_none()
    }

    pub fn show(&self, path: &Path) -> String {
        self.at(path).display().to_string()
    }

    pub fn mkdir(&self, path: &Path, mode: u32) -> anyhow::Result<()> {
        let p = self.at(path);
        let existed = p.is_dir();
        fs::create_dir_all(&p).with_context(|| format!("creating {}", p.display()))?;
        if !existed {
            fs::set_permissions(&p, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    pub fn write(&self, path: &Path, bytes: &[u8], mode: u32) -> anyhow::Result<()> {
        let p = self.at(path);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        write(&p, bytes, mode)
    }

    pub fn read_to_string(&self, path: &Path) -> anyhow::Result<Option<String>> {
        match fs::read_to_string(self.at(path)) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.show(path))),
        }
    }

    pub fn read(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        match fs::read(self.at(path)) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.show(path))),
        }
    }

    pub fn remove_if_exists(&self, path: &Path) -> anyhow::Result<bool> {
        match fs::remove_file(self.at(path)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("removing {}", self.show(path))),
        }
    }

    /// Copies the binary into place, unless it's already the one there.
    /// Writing a new file and renaming it works while the old one runs.
    pub fn install_binary(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let dest = self.at(to);
        if let (Ok(a), Ok(b)) = (from.canonicalize(), dest.canonicalize())
            && a == b
        {
            return Ok(());
        }
        let bytes = fs::read(from).with_context(|| format!("reading {}", from.display()))?;
        write(&dest, &bytes, 0o755)
    }

    /// Replaces `to` with a copy of `from`, so files deleted upstream go too.
    pub fn replace_dir(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let dest = self.at(to);
        if let (Ok(a), Ok(b)) = (from.canonicalize(), dest.canonicalize())
            && a == b
        {
            return Ok(());
        }
        let fresh = dest.with_extension("new");
        if fresh.exists() {
            fs::remove_dir_all(&fresh)?;
        }
        copy_tree(from, &fresh)?;
        if dest.exists() {
            fs::remove_dir_all(&dest)
                .with_context(|| format!("removing the old {}", dest.display()))?;
        }
        fs::rename(&fresh, &dest)?;
        Ok(())
    }
}

fn copy_tree(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(to)?;
    fs::set_permissions(to, fs::Permissions::from_mode(0o755))?;
    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type()?.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            fs::copy(&src, &dst).with_context(|| format!("copying {}", src.display()))?;
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o644))?;
        }
    }
    Ok(())
}

/// The service user's ids.
pub struct Owner {
    uid: u32,
    gid: u32,
}

impl Owner {
    pub fn lookup(user: &str) -> anyhow::Result<Self> {
        let id = |flag: &str| -> anyhow::Result<u32> {
            let out = Command::new("id").args([flag, user]).output()?;
            if !out.status.success() {
                bail!("no user {user}");
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().parse()?)
        };
        Ok(Owner {
            uid: id("-u")?,
            gid: id("-g")?,
        })
    }

    pub fn chown(&self, path: &Path) -> anyhow::Result<()> {
        chown(path, Some(self.uid), Some(self.gid))
            .with_context(|| format!("chown {}", path.display()))
    }

    /// Root keeps ownership; the service's group can read it.
    pub fn chgrp(&self, path: &Path) -> anyhow::Result<()> {
        chown(path, None, Some(self.gid)).with_context(|| format!("chgrp {}", path.display()))
    }

    /// Hands a directory's files to the service user, private to it.
    pub fn chown_tree(&self, dir: &Path, file_mode: u32) -> anyhow::Result<()> {
        self.chown(dir)?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                self.chown(&entry.path())?;
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(file_mode))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_env_keeps_other_lines() {
        let before = "# Where guests go.\nPARTY_PUBLIC_URL=https://old.example\n\n#PARTY_TZ=America/Chicago\nPARTY_LISTEN=0.0.0.0:6565\nRUST_LOG=debug\n";
        let after = set_env(
            before,
            &[
                ("PARTY_PUBLIC_URL", Some("https://new.example".into())),
                ("PARTY_TZ", Some("Europe/Oslo".into())),
                ("PARTY_LISTEN", None),
                ("PARTY_ADMIN_URL", Some("http://127.0.0.1:6566".into())),
            ],
        );
        assert_eq!(
            after,
            "# Where guests go.\nPARTY_PUBLIC_URL=https://new.example\n\nPARTY_TZ=Europe/Oslo\n#PARTY_LISTEN=0.0.0.0:6565\nRUST_LOG=debug\nPARTY_ADMIN_URL=http://127.0.0.1:6566\n"
        );
        // Rerunning with the same answers changes nothing.
        let settings = [("PARTY_PUBLIC_URL", Some("https://new.example".to_string()))];
        assert_eq!(set_env(&after, &settings), after);
    }

    #[test]
    fn parse_env_reads_live_lines() {
        let env = parse_env(
            "#PARTY_TZ=x\nPARTY_PUBLIC_URL=\"https://a.example\"\n  PARTY_LISTEN = 127.0.0.1:1\n",
        );
        assert_eq!(env.get("PARTY_PUBLIC_URL").unwrap(), "https://a.example");
        assert_eq!(env.get("PARTY_LISTEN").unwrap(), "127.0.0.1:1");
        assert!(!env.contains_key("PARTY_TZ"));
    }
}
