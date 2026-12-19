//! How a launch gets its job onto the instance, and the boot-start kit.
//!
//! A launch takes one of two paths, chosen once before the first attempt:
//!
//! - `LaunchPath::Ssh`: wait for SSH, upload the code, then send the start
//!   request over SSH. Every launch took this path before the boot path.
//! - `LaunchPath::Boot`: for code from a repository and ref. Before the
//!   create request the CLI publishes a kit (the code archive, the same start
//!   payload the SSH path sends, the commit, and `boot.sh`, which unpacks and
//!   starts them) where a kit server serves it once, and adds a small starter
//!   to the onstart script. Vast caps the onstart length, so the starter only
//!   waits for the guard, downloads the kit, checks its SHA-256 and hands the
//!   expected commit to `boot.sh`. The instance does this as soon as it boots
//!   and starts the job under the same supervisor, so the command runs while
//!   the CLI is still waiting for SSH.
//!
//! The kit server is the MCP server (`GPU_KIT_DIR`, `GPU_KIT_URL`): a kit is
//! a file named by a random 256-bit token, removed when it is downloaded or
//! when it expires. The instance never holds a GitHub credential: the CLI
//! fetched the commit itself, as on the SSH path.
//!
//! Invariants, each checked below and tested:
//! - The starter runs after the expiry guard and waits until the guard's state
//!   says `armed`; otherwise it reports a failed job and starts nothing.
//! - The starter checks the kit's SHA-256 (fixed in the onstart script), and
//!   `boot.sh` checks that the kit holds the commit the onstart script names;
//!   otherwise they report a failed job.
//! - Every failure before the command starts lands in the job's log and
//!   status as a failed job with its reason, and touches neither the guard
//!   nor its state, so the instance still expires.
//! - The boot path writes the same state directory, log, status and outputs
//!   layout as the SSH path.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::ctx::Env;
use crate::error::{Error, Result};
use crate::provider::Provider;
use crate::pyfmt::shell_quote;
use crate::source::SourceInfo;

/// The directory the kit server serves kits from.
pub(crate) const KIT_DIR_ENV: &str = "GPU_KIT_DIR";
/// The URL kits are served under: `GPU_KIT_URL/TOKEN`.
pub(crate) const KIT_URL_ENV: &str = "GPU_KIT_URL";
/// The longest `GPU_KIT_URL` accepted, so the starter fits the onstart limit.
pub(crate) const MAX_KIT_URL: usize = 120;
/// How long the starter waits for the expiry guard to arm.
const GUARD_WAIT_SECONDS: u32 = 60;

/// How a launch gets its job onto the instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LaunchPath {
    /// Upload and start over SSH, for this reason.
    Ssh(SshReason),
    /// The boot script downloads a kit from this drop and starts the job.
    Boot(KitDrop),
}

/// Why a launch takes the SSH path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SshReason {
    /// The code is a local folder, not a repository and ref.
    LocalFolder,
    /// The provider's boot script cannot start jobs.
    Provider,
    /// `--env` values would have to sit in the kit on the kit server.
    ForwardedEnv,
    /// No kit server is configured.
    NoKitServer,
    /// The configured kit server is not an absolute directory and an https
    /// URL of a safe length.
    BadKitServer,
}

impl SshReason {
    pub(crate) fn text(self) -> &'static str {
        match self {
            SshReason::LocalFolder => "the code is a local folder",
            SshReason::Provider => "the provider's boot script cannot start jobs",
            SshReason::ForwardedEnv => "--env values are never put in a kit",
            SshReason::NoKitServer => "no kit server is configured (GPU_KIT_DIR and GPU_KIT_URL)",
            SshReason::BadKitServer => {
                "GPU_KIT_DIR must be an absolute directory and GPU_KIT_URL an https URL of at most 120 characters"
            }
        }
    }
}

impl LaunchPath {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            LaunchPath::Ssh(_) => "ssh",
            LaunchPath::Boot(_) => "boot",
        }
    }

    /// The path for a launch: boot only when every condition holds.
    pub(crate) fn choose(
        env: &Env,
        provider_boots: bool,
        source: Option<&SourceInfo>,
        forwards_env: bool,
    ) -> LaunchPath {
        if source.is_none() {
            return LaunchPath::Ssh(SshReason::LocalFolder);
        }
        if !provider_boots {
            return LaunchPath::Ssh(SshReason::Provider);
        }
        if forwards_env {
            return LaunchPath::Ssh(SshReason::ForwardedEnv);
        }
        let (Some(dir), Some(url)) = (env.get(KIT_DIR_ENV), env.get(KIT_URL_ENV)) else {
            return LaunchPath::Ssh(SshReason::NoKitServer);
        };
        let dir = PathBuf::from(dir);
        let url = url.trim_end_matches('/');
        if !dir.is_absolute() || !safe_url(url) {
            return LaunchPath::Ssh(SshReason::BadKitServer);
        }
        LaunchPath::Boot(KitDrop {
            dir,
            url: url.into(),
        })
    }

    /// The path once the provider is chosen. Without `--provider` the
    /// interactive picker can choose Modal, whose boot script cannot start
    /// jobs, after `choose` already picked the boot path.
    pub(crate) fn for_provider(self, provider: Provider) -> LaunchPath {
        match self {
            LaunchPath::Boot(_) if provider != Provider::Vast => {
                LaunchPath::Ssh(SshReason::Provider)
            }
            path => path,
        }
    }
}

/// An https URL of URL-safe characters only, so it needs no quoting.
pub(crate) fn safe_url(url: &str) -> bool {
    url.len() <= MAX_KIT_URL
        && url.strip_prefix("https://").is_some_and(|rest| {
            !rest.is_empty()
                && !rest.starts_with('/')
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~:/".contains(&b))
        })
}

/// Where kits are written, and the URL the kit server serves them under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KitDrop {
    pub(crate) dir: PathBuf,
    pub(crate) url: String,
}

/// What a kit holds.
pub(crate) struct KitContents<'a> {
    /// The code archive, as the SSH path uploads it (a gzipped tar).
    pub(crate) code: &'a Path,
    /// The start payload, as the SSH path sends it on stdin.
    pub(crate) start: &'a str,
    /// `BootJob::script`: unpacks the code and runs the start payload.
    pub(crate) boot: &'a str,
    /// The commit the code archive was made from.
    pub(crate) commit: &'a str,
}

/// A published kit. Dropping it removes it from the drop, so a kit the
/// instance never fetched does not outlive its attempt.
#[derive(Debug)]
pub(crate) struct Kit {
    path: PathBuf,
    meta: PathBuf,
    pub(crate) url: String,
    pub(crate) sha256: String,
    /// When the kit server stops serving it (epoch seconds).
    pub(crate) expires_at: i64,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `n` random bytes from the operating system, as hex.
pub(crate) fn random_hex(n: usize) -> Result<String> {
    let mut bytes = vec![0u8; n];
    getrandom::fill(&mut bytes).map_err(|e| Error::msg(format!("No randomness: {e}")))?;
    Ok(hex(&bytes))
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| crate::error::os_error(&e, path))?;
    file.write_all(bytes)
        .map_err(|e| crate::error::os_error(&e, path))
}

/// The kit as a gzipped tar of `boot.sh`, `commit`, `nonce`, `start.sh` and
/// `code.tgz`. The nonce is 256 random bits, so the kit's SHA-256, which
/// names it on the kit server, cannot be guessed from its other contents.
fn pack(contents: &KitContents) -> Result<Vec<u8>> {
    let nonce = random_hex(32)?;
    let code = fs::read(contents.code).map_err(|e| crate::error::os_error(&e, contents.code))?;
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    for (name, bytes) in [
        ("boot.sh", contents.boot.as_bytes()),
        ("commit", contents.commit.as_bytes()),
        ("nonce", nonce.as_bytes()),
        ("start.sh", contents.start.as_bytes()),
        ("code.tgz", &code[..]),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        tar.append_data(&mut header, name, bytes)?;
    }
    Ok(tar.into_inner()?.finish()?)
}

impl Kit {
    /// Write the kit and its `{expires_at}` record under its SHA-256, which is
    /// also the single-use token in its URL. The record goes last, so the
    /// server serves only complete kits.
    pub(crate) fn publish(drop: &KitDrop, contents: &KitContents, expires_at: i64) -> Result<Kit> {
        use sha2::Digest;
        use std::os::unix::fs::PermissionsExt;
        // Tighten only a directory made here: GPU_KIT_DIR may name a shared
        // directory such as /tmp, whose mode is not ours to change. Each kit
        // is written 0600 either way.
        if !drop.dir.is_dir() {
            fs::create_dir_all(&drop.dir).map_err(|e| crate::error::os_error(&e, &drop.dir))?;
            fs::set_permissions(&drop.dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| crate::error::os_error(&e, &drop.dir))?;
        }
        let bytes = pack(contents)?;
        let sha256 = hex(&sha2::Sha256::digest(&bytes));
        let token = sha256.clone();
        let kit = Kit {
            path: drop.dir.join(format!("{token}.tgz")),
            meta: drop.dir.join(format!("{token}.json")),
            url: format!("{}/{token}", drop.url),
            sha256,
            expires_at,
        };
        write_new(&kit.path, &bytes)?;
        let record = format!("{{\"expires_at\": {expires_at}}}\n");
        let staged = drop.dir.join(format!("{token}.json.tmp"));
        write_new(&staged, record.as_bytes())?;
        fs::rename(&staged, &kit.meta).map_err(|e| crate::error::os_error(&e, &kit.meta))?;
        Ok(kit)
    }

    /// Whether the kit server still holds the kit (it was not fetched yet).
    #[cfg(test)]
    pub(crate) fn unused(&self) -> bool {
        self.path.exists()
    }
}

impl Drop for Kit {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.meta);
        let _ = fs::remove_file(&self.path);
    }
}

/// Where a boot-started job goes on the instance: the same state directory
/// and job directory the SSH path uses.
pub(crate) struct BootJob<'a> {
    pub(crate) run_id: &'a str,
    pub(crate) commit: &'a str,
}

impl BootJob<'_> {
    /// `R` (the job's state directory), `K` (the kit's scratch directory)
    /// and `f`, which writes its reason to `$R.failed`, removes the kit and
    /// stops. The CLI's `boot` request turns that file into a failed job in
    /// the usual layout. `f` never touches the expiry guard or its state.
    fn prologue(&self) -> String {
        format!(
            "T={}; R=/root/.local/state/gpu-run/$T; K=$R.kit\n\
             f() {{ echo \"$1\" >\"$R.failed\"; rm -rf \"$K\"; exit 1; }}\n",
            shell_quote(self.run_id),
        )
    }

    /// `boot.sh` in the kit, run as `bash boot.sh COMMIT` by the starter
    /// once the kit's checksum matched: refuse a kit of another commit, then
    /// unpack the code into the job directory and start the job as the SSH
    /// path's start request does.
    pub(crate) fn script(&self) -> String {
        format!(
            r#"{prologue}export HOME=/root
J=/workspace/gpu-run-$T
[ "$(cat "$K/commit")" = "$1" ] || f "the job kit is not commit $1"
mkdir -p "$J" && tar -xzf "$K/code.tgz" --no-same-owner -C "$J" || f "unpacking the job code failed"
bash "$K/start.sh" start "$R" "$T" >/dev/null || f "the job runner did not start"
rm -rf "$K"
"#,
            prologue = self.prologue(),
        )
    }

    /// The starter, run as `bash -c STARTER _ GUARD_DIR`: once the guard
    /// is armed, download the kit, check its SHA-256 (its name), and run its
    /// `boot.sh` with the commit this launch asked for. A state directory or
    /// failure from before means onstart ran already (a restart): it does
    /// nothing.
    pub(crate) fn starter(&self, kit: &Kit) -> String {
        format!(
            r#"{prologue}[ -e "$R" ] || [ -e "$R.failed" ] && exit 0
mkdir -p "$K" || exit 1
until grep -sqx status=armed "$1/state"; do [ $SECONDS -gt {wait} ] && f "the expiry guard did not arm"; sleep 1; done
s={sha}; curl -fsS --retry 5 --retry-connrefused -m 900 -o "$K/kit" {base}/$s || f "the job kit download failed"
echo "$s  $K/kit" | sha256sum -c --status || f "the job kit failed its checksum"
tar -xzf "$K/kit" -C "$K" || f "the job kit could not be unpacked"
exec bash "$K/boot.sh" {commit}
"#,
            prologue = self.prologue(),
            wait = GUARD_WAIT_SECONDS,
            base = shell_quote(kit.url.rsplit_once('/').map_or("", |(base, _)| base)),
            sha = kit.sha256,
            commit = shell_quote(self.commit),
        )
    }

    /// The onstart line: the starter in its own session, so it outlives the
    /// onstart script, and in the background, so the boot setup goes on.
    /// It reads the guard's directory from the guard line before it.
    pub(crate) fn starter_line(&self, kit: &Kit) -> String {
        format!(
            "(setsid bash -c {} _ \"$GPU_EXPIRE\" </dev/null >/dev/null 2>&1 &)",
            shell_quote(&self.starter(kit))
        )
    }
}

#[cfg(test)]
mod tests;
