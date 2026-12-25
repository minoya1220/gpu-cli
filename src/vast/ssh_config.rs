//! Managed `vast-<id>` SSH aliases in `~/.ssh/vst_config`.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::ctx::Env;
use crate::error::{os_error, Error, Result};
use crate::pyfmt::{is_digits, py_str};
use crate::pyjson::{Dict, Value};
use crate::ssh_key::SshKey;

const INCLUDE: &[u8] = b"Include ~/.ssh/vst_config\n";
static HOST_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^Host vast-(\d+)\n(?:[ \t]+[^\n]*\n)*").unwrap());
static INCLUDE_LINE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?i-u)^[ \t]*Include[ \t]+~/.ssh/vst_config[ \t\r]*$").unwrap()
});
static HOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9.-]+$").unwrap());

fn ssh_dir(env: &Env) -> PathBuf {
    env.home().join(".ssh")
}

fn managed_path(env: &Env) -> PathBuf {
    ssh_dir(env).join("vst_config")
}

/// `bytes.splitlines()`: splits on `\n`, `\r\n` and `\r`.
fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'\n' => {
                lines.push(&data[start..i]);
                start = i + 1;
            }
            b'\r' => {
                lines.push(&data[start..i]);
                if data.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

/// `Path.read_text()`, with its universal newlines: `\r\n` and `\r` read as `\n`.
fn read_text(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path).map_err(|e| os_error(&e, path))?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn ensure_include(env: &Env) -> Result<()> {
    let directory = ssh_dir(env);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .map_err(|e| os_error(&e, &directory))?;
    let config = directory.join("config");
    crate::atomic_file::update(&config, |original| {
        if !split_lines(original)
            .iter()
            .any(|line| INCLUDE_LINE.is_match(line))
        {
            // The Include must precede all Host/Match blocks for SSH precedence.
            let mut content = INCLUDE.to_vec();
            content.extend_from_slice(original);
            Ok(content)
        } else {
            Ok(original.to_vec())
        }
    })
}

fn without_entry(content: &str, instance_id: &str) -> String {
    HOST_BLOCK
        .replace_all(content, |caps: &regex::Captures| {
            if &caps[1] == instance_id {
                String::new()
            } else {
                caps[0].to_string()
            }
        })
        .into_owned()
}

/// Why `update_host` did not write an alias.
#[derive(Debug)]
pub enum HostError {
    /// The SSH endpoint is not provisioned yet; `wait_for_ssh` keeps polling.
    NotReady(String),
    Failed(Error),
}

impl From<Error> for HostError {
    fn from(err: Error) -> Self {
        HostError::Failed(err)
    }
}

impl From<HostError> for Error {
    fn from(err: HostError) -> Self {
        match err {
            HostError::NotReady(text) => Error::msg(text),
            HostError::Failed(err) => err,
        }
    }
}

/// Whether a listed instance is a Vast VM: Vast boots VMs only from its
/// `vastai/kvm` images, under any tag or digest.
pub(crate) fn is_vm(instance: &Dict) -> bool {
    let Some(Value::Str(image)) = instance.get("image_uuid") else {
        return false;
    };
    let image = image.strip_prefix("docker.io/").unwrap_or(image);
    let repository = image.split(['@', ':']).next().unwrap_or("");
    repository == "vastai/kvm"
}

/// The SSH host and port to reach `instance`, as Vast's instance list names them.
/// A container answers on Vast's proxy (`ssh_host:ssh_port`). A VM does not:
/// it answers only directly, on `public_ipaddr` and the host port Vast maps
/// to its port 22.
fn endpoint(instance: &Dict) -> (Option<String>, String) {
    if !is_vm(instance) {
        let host = match instance.get("ssh_host") {
            Some(Value::Str(host)) => Some(host.clone()),
            _ => None,
        };
        return (
            host,
            py_str(instance.get("ssh_port").unwrap_or(&Value::Null)),
        );
    }
    let host = match instance.get("public_ipaddr") {
        Some(Value::Str(address)) => Some(address.trim().to_string()),
        _ => None,
    };
    let port = instance
        .get("ports")
        .and_then(Value::as_dict)
        .and_then(|ports| ports.get("22/tcp"))
        .and_then(Value::as_list)
        .and_then(|mappings| mappings.first())
        .and_then(Value::as_dict)
        .and_then(|mapping| mapping.get("HostPort"))
        .map(py_str)
        .unwrap_or_default();
    (host, port)
}

/// The endpoint the managed alias names, as `HOST:PORT`, and its route.
pub(crate) fn describe_endpoint(instance: &Dict) -> (String, &'static str) {
    let (host, port) = endpoint(instance);
    let route = if is_vm(instance) { "direct" } else { "proxy" };
    (format!("{}:{port}", host.unwrap_or_default()), route)
}

/// Write the instance's managed alias, naming `key` as its identity.
pub fn update_host(
    env: &Env,
    key: &SshKey,
    instance: &Dict,
) -> std::result::Result<String, HostError> {
    let instance_id = py_str(instance.get("id").ok_or_else(|| Error::key("id"))?);
    if !is_digits(&instance_id) {
        return Err(Error::msg("Invalid instance ID for SSH host").into());
    }
    let (host, port) = endpoint(instance);
    let Some(host) = host.filter(|host| HOST.is_match(host)) else {
        return Err(HostError::NotReady(format!(
            "Instance {instance_id} has no usable SSH host yet"
        )));
    };
    if !is_digits(&port) || !port.parse::<u64>().is_ok_and(|p| (1..=65535).contains(&p)) {
        return Err(HostError::NotReady(format!(
            "Instance {instance_id} has no usable SSH port yet"
        )));
    }
    ensure_include(env)?;
    let path = managed_path(env);
    let timeout = crate::ssh::config_timeout();
    let known = known_hosts(env, &instance_id);
    let known_text = known.to_string_lossy();
    if known_text.contains(['"', '\n', '\r']) {
        return Err(Error::msg(format!(
            "Unusable state directory for SSH host keys: {known_text}"
        ))
        .into());
    }
    // Best effort: without the directory ssh still connects; it only
    // cannot record the key, which no other instance would read anyway.
    if let Some(directory) = known.parent() {
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory);
    }
    let identity = key.identity_file();
    let entry = format!(
        "Host vast-{instance_id}\n  HostName {host}\n  Port {port}\n  User root\n  IdentityFile \
            {identity}\n  StrictHostKeyChecking accept-new\n  UserKnownHostsFile \"{known_text}\"\n  \
            ServerAliveInterval 15\n  ServerAliveCountMax 4\n{timeout}"
    );
    let endpoint = format!("Host vast-{instance_id}\n  HostName {host}\n  Port {port}\n");
    let moved = std::cell::Cell::new(false);
    crate::atomic_file::update(&path, |original| {
        let current = String::from_utf8_lossy(original)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        // Preserve ordering and avoid a rename on every readiness poll.
        if HOST_BLOCK
            .captures_iter(&current)
            .any(|caps| caps[1] == instance_id && caps[0] == entry)
        {
            return Ok(original.to_vec());
        }
        // Only a new or moved endpoint is another host; a changed identity
        // or option keeps the key ssh pinned for this one.
        moved.set(
            !HOST_BLOCK
                .captures_iter(&current)
                .any(|caps| caps[1] == instance_id && caps[0].starts_with(&endpoint)),
        );
        let rest = without_entry(&current, &instance_id);
        Ok(if rest.trim_end_matches('\n').is_empty() {
            entry.clone()
        } else {
            format!("{}\n{entry}", rest.trim_end_matches('\n'))
        }
        .into_bytes())
    })?;
    // A new or moved endpoint starts without host keys recorded for the old one.
    if moved.get() {
        remove_known_hosts(&known)?;
    }
    Ok(format!("vast-{instance_id}"))
}

/// The host keys ssh records for one managed instance alias. Rented hosts
/// reuse addresses and ports, so a key from an earlier rental must never
/// meet a new instance: each alias gets its own file, outside the user's
/// `~/.ssh/known_hosts`, which gpu never reads or writes.
pub(crate) fn known_hosts(env: &Env, instance_id: &str) -> PathBuf {
    env.xdg("XDG_STATE_HOME", ".local/state")
        .join("gpu")
        .join("known_hosts")
        .join(format!("vast-{instance_id}"))
}

/// Forget the host key recorded for an instance, so ssh records the key it
/// meets next (`StrictHostKeyChecking accept-new`). Only for an instance
/// that is still booting: a VM can answer with one key early in boot and
/// another once its own sshd runs.
pub(crate) fn forget_host_key(env: &Env, instance_id: &str) -> Result<()> {
    remove_known_hosts(&known_hosts(env, instance_id))
}

/// Delete an alias's host keys. Only a file that is still there afterwards
/// is an error; one that never existed (or whose directory cannot) is not.
fn remove_known_hosts(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if path.exists() => Err(os_error(&e, path)),
        _ => Ok(()),
    }
}

/// Whether gpu has written a managed stanza for this instance.
pub fn has_host(env: &Env, instance_id: &str) -> Result<bool> {
    let path = managed_path(env);
    if !path.exists() {
        return Ok(false);
    }
    let content = read_text(&path)?;
    Ok(HOST_BLOCK
        .captures_iter(&content)
        .any(|caps| &caps[1] == instance_id))
}

/// Remove only this instance's managed stanza and its host keys; never edit
/// user SSH config.
pub fn remove_host(env: &Env, instance_id: &str) -> Result<()> {
    remove_known_hosts(&known_hosts(env, instance_id))?;
    let path = managed_path(env);
    if !path.exists() {
        return Ok(());
    }
    crate::atomic_file::update(&path, |original| {
        Ok(without_entry(&String::from_utf8_lossy(original), instance_id).into_bytes())
    })
}
