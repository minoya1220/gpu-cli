//! The SSH key gpu names in its managed Vast and AMD aliases: the
//! `ssh_key` setting in `config.json`. gpu checks the key files' presence,
//! type and permissions, and reads only the public key; it never opens the
//! private key.
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::ctx::Env;
use crate::error::{Error, ExitCode, Result};
use crate::pyjson::{Dict, Value};

/// The config key.
pub(crate) const SETTING: &str = "ssh_key";
/// The key used when `ssh_key` is unset.
pub(crate) const DEFAULT: &str = "~/.ssh/id_ed25519";

/// Where the key came from. Only a key the owner named is checked strictly:
/// a setup that never set `ssh_key` (its key may live only in an agent)
/// keeps working exactly as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Default,
    Configured,
}

/// A validated private-key path. Invariants, held from construction: the
/// path is `~/...` or absolute, names a file (not a directory or `.pub`),
/// and holds no character that ssh_config would expand or that could end
/// the `IdentityFile` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshKey {
    /// As written in config.json; what the managed aliases name.
    text: String,
    /// `text` with `~` expanded to `$HOME`.
    path: PathBuf,
    source: Source,
}

fn invalid(value: &str, why: &str) -> Error {
    Error::status(
        ExitCode::NotSetup,
        format!(
            "Config '{SETTING}' {value} {why}. Set it to the private key path, such as \
             \"~/.ssh/id_rsa\"; the public key must be the same path plus .pub."
        ),
    )
}

impl SshKey {
    /// The key `config.json` names.
    pub(crate) fn load(env: &Env) -> Result<SshKey> {
        Self::from_config(&crate::config::load_config(env)?, env)
    }

    /// The key a loaded config names: `ssh_key`, or the default when unset.
    pub(crate) fn from_config(cfg: &Dict, env: &Env) -> Result<SshKey> {
        let (text, source) = match cfg.get(SETTING) {
            None => (DEFAULT, Source::Default),
            Some(Value::Str(text)) => (text.as_str(), Source::Configured),
            Some(other) => {
                return Err(invalid(
                    &crate::pyjson::dumps(other, None),
                    "must be a path string",
                ))
            }
        };
        let shown = crate::pyjson::dumps(&Value::str(text), None);
        if text
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\\' | '%' | '$'))
        {
            return Err(invalid(
                &shown,
                "contains a control character, quote, backslash, % or $",
            ));
        }
        let path = if let Some(rest) = text.strip_prefix("~/") {
            env.home().join(rest)
        } else if text.starts_with('/') {
            PathBuf::from(text)
        } else {
            return Err(invalid(&shown, "must start with ~/ or /"));
        };
        if text.ends_with('/') || path.file_name().is_none() {
            return Err(invalid(&shown, "must name a key file"));
        }
        if text.ends_with(".pub") {
            return Err(invalid(&shown, "names a public key"));
        }
        Ok(SshKey {
            text: text.to_string(),
            path,
            source,
        })
    }

    /// The private key path as configured.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// The `IdentityFile` argument: quoted when ssh_config would split it.
    pub(crate) fn identity_file(&self) -> String {
        if self
            .text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-+/~@,=:".contains(c))
        {
            self.text.clone()
        } else {
            format!("\"{}\"", self.text)
        }
    }

    pub(crate) fn public(&self) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".pub");
        PathBuf::from(name)
    }

    /// The public key line, when the `.pub` file can be read.
    pub(crate) fn public_key(&self) -> Option<String> {
        std::fs::read_to_string(self.public()).ok()
    }

    /// The public key path as the owner wrote it, for messages.
    pub(crate) fn public_text(&self) -> String {
        format!("{}.pub", self.text)
    }

    /// The private key path for a shell command: as written when the shell
    /// would not split it or expand more than `~`.
    fn shell_text(&self) -> String {
        if self.identity_file() == self.text {
            self.text.clone()
        } else {
            crate::pyfmt::shell_quote(&self.path.to_string_lossy())
        }
    }

    pub(crate) fn is_configured(&self) -> bool {
        self.source == Source::Configured
    }

    /// The private key's file name, which uploads must never carry.
    pub(crate) fn file_name(&self) -> &std::ffi::OsStr {
        self.path.file_name().unwrap_or_default()
    }

    /// Before a launch or setup check: a configured key must exist as a
    /// private key only its owner can read, with its public key beside it.
    /// The default key is left to ssh, as it always was.
    pub(crate) fn check(&self) -> Result<()> {
        if self.source == Source::Default {
            return Ok(());
        }
        self.check_file(&self.path, &self.text)?;
        let metadata = std::fs::metadata(&self.path).map_err(|e| self.missing(&self.text, &e))?;
        // ssh itself refuses such a key ("UNPROTECTED PRIVATE KEY FILE").
        if metadata.uid() == rustix::process::getuid().as_raw()
            && metadata.permissions().mode() & 0o077 != 0
        {
            return Err(Error::status(
                ExitCode::NotSetup,
                format!(
                    "SSH key {} can be read by other users, so ssh would refuse it. \
                     Run: chmod 600 {}",
                    self.text,
                    self.shell_text()
                ),
            ));
        }
        self.check_file(&self.public(), &self.public_text())
    }

    /// The public key, which provider setup checks read.
    pub(crate) fn check_public(&self) -> Result<()> {
        self.check_file(&self.public(), &self.public_text())
    }

    fn check_file(&self, path: &Path, text: &str) -> Result<()> {
        let metadata = std::fs::metadata(path).map_err(|e| self.missing(text, &e))?;
        if !metadata.is_file() {
            return Err(Error::status(
                ExitCode::NotSetup,
                format!("SSH key {text} is not a regular file. {}", self.hint()),
            ));
        }
        // access(2) answers without opening the file, so the private key's
        // contents are never read.
        rustix::fs::access(path, rustix::fs::Access::READ_OK).map_err(|_| {
            Error::status(
                ExitCode::NotSetup,
                format!("SSH key {text} is not readable by you. {}", self.hint()),
            )
        })
    }

    fn missing(&self, text: &str, error: &std::io::Error) -> Error {
        Error::status(
            ExitCode::NotSetup,
            format!(
                "SSH key {text} is unusable ({}). {}",
                crate::error::os_message(error, None),
                self.hint()
            ),
        )
    }

    fn hint(&self) -> String {
        let setting = if self.is_configured() {
            format!("config '{SETTING}' names it")
        } else {
            format!("it is the default; set '{SETTING}' in config.json to use another key")
        };
        format!(
            "Create the key pair, then register {} with the provider ({setting}).",
            self.public_text()
        )
    }
}
