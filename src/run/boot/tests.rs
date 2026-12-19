use super::*;
use crate::testing::TestEnv;
use std::process::Command;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn source() -> SourceInfo {
    SourceInfo {
        repo: "https://github.com/acme/widgets".into(),
        git_ref: "main".into(),
        commit: COMMIT.into(),
    }
}

fn kit_env(dir: &str, url: &str) -> Env {
    Env::default().with(KIT_DIR_ENV, dir).with(KIT_URL_ENV, url)
}

#[test]
fn only_a_repo_job_with_a_kit_server_and_no_forwarded_env_boots() {
    let env = kit_env("/srv/kits", "https://gpu.example.com/job-kit/");
    let choose = |env: &Env, boots, source: Option<&SourceInfo>, forwards| {
        LaunchPath::choose(env, boots, source, forwards)
    };
    assert_eq!(
        choose(&env, true, Some(&source()), false),
        LaunchPath::Boot(KitDrop {
            dir: "/srv/kits".into(),
            url: "https://gpu.example.com/job-kit".into(),
        })
    );
    let ssh = |reason| LaunchPath::Ssh(reason);
    assert_eq!(choose(&env, true, None, false), ssh(SshReason::LocalFolder));
    assert_eq!(
        choose(&env, false, Some(&source()), false),
        ssh(SshReason::Provider)
    );
    assert_eq!(
        choose(&env, true, Some(&source()), true),
        ssh(SshReason::ForwardedEnv)
    );
    assert_eq!(
        choose(&Env::default(), true, Some(&source()), false),
        ssh(SshReason::NoKitServer)
    );
    for (dir, url) in [
        ("kits", "https://gpu.example.com/job-kit"),
        ("/srv/kits", "http://gpu.example.com/job-kit"),
        ("/srv/kits", "https://gpu.example.com/job kit"),
        ("/srv/kits", "https://gpu.example.com/'$(x)"),
        ("/srv/kits", &format!("https://{}", "h".repeat(MAX_KIT_URL))),
    ] {
        assert_eq!(
            choose(&kit_env(dir, url), true, Some(&source()), false),
            ssh(SshReason::BadKitServer),
            "{dir} {url}"
        );
    }
}

/// A gzipped tar holding `train.py`, as the SSH path uploads code.
fn code_archive(env: &TestEnv) -> PathBuf {
    let path = env.root.join("code.tgz");
    let gzip = flate2::write::GzEncoder::new(
        fs::File::create(&path).unwrap(),
        flate2::Compression::fast(),
    );
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_size(9);
    header.set_mode(0o600);
    header.set_cksum();
    tar.append_data(&mut header, "train.py", &b"print(1)\n"[..])
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
    path
}

/// A start payload that records how it was called, as the runner's `start`
/// creates the job's state directory.
const START_STUB: &str = "mkdir \"$2\" && printf '%s ' \"$@\" >\"$2/started\"\n";

fn drop_in(env: &TestEnv) -> KitDrop {
    KitDrop {
        dir: env.root.join("kits"),
        url: "https://gpu.example.com/job-kit".into(),
    }
}

fn job(commit: &str) -> BootJob<'_> {
    BootJob {
        run_id: "job-1",
        commit,
    }
}

/// `text` with the instance's /root and /workspace under the test root.
fn localize(env: &TestEnv, text: &str) -> String {
    text.replace("/root/", &format!("{}/root/", env.root.display()))
        .replace(
            "HOME=/root\n",
            &format!("HOME={}/root\n", env.root.display()),
        )
        .replace("/workspace/", &format!("{}/workspace/", env.root.display()))
}

fn publish(env: &TestEnv, start: &str) -> Kit {
    let code = code_archive(env);
    let boot = localize(env, &job(COMMIT).script());
    let contents = KitContents {
        code: &code,
        start,
        boot: &boot,
        commit: COMMIT,
    };
    Kit::publish(&drop_in(env), &contents, 2_000_000_000).unwrap()
}

#[test]
fn a_kit_is_private_names_its_checksum_and_is_removed_when_dropped() {
    use sha2::Digest;
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let kit = publish(&env, START_STUB);
    let token = kit.url.rsplit('/').next().unwrap().to_string();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    let dir = drop_in(&env).dir;
    let bytes = fs::read(dir.join(format!("{token}.tgz"))).unwrap();
    assert_eq!(kit.sha256, hex(&sha2::Sha256::digest(&bytes)));
    assert_eq!(token, kit.sha256, "a kit is named by its checksum");
    let record = fs::read_to_string(dir.join(format!("{token}.json"))).unwrap();
    assert_eq!(record, "{\"expires_at\": 2000000000}\n");
    for path in [dir.clone(), dir.join(format!("{token}.tgz"))] {
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o077;
        assert_eq!(mode, 0, "{}", path.display());
    }
    let mut names: Vec<String> = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]))
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["boot.sh", "code.tgz", "commit", "nonce", "start.sh"]
    );
    // Two kits of the same contents never share a token.
    let other = publish(&env, START_STUB);
    assert_ne!(other.url, kit.url);
    assert!(kit.unused());
    drop(kit);
    assert!(!dir.join(format!("{token}.tgz")).exists());
    assert!(!dir.join(format!("{token}.json")).exists());
}

/// Runs the starter as the instance would, with /root and /workspace under
/// the test root, the guard's state as given, and a `curl` that serves each
/// kit in `served/` once, by its token.
struct Instance {
    env: TestEnv,
    root: PathBuf,
    jobdir: PathBuf,
}

const GUARD_ARMED: &str = "deadline=2000000000\ntoken=t\npid=1\nstatus=armed\n";

impl Instance {
    fn new(guard: Option<&str>) -> Instance {
        let env = TestEnv::new();
        let state = env.root.join("guard");
        fs::create_dir_all(&state).unwrap();
        if let Some(guard) = guard {
            fs::write(state.join("state"), guard).unwrap();
        }
        fs::create_dir_all(env.root.join("served")).unwrap();
        env.executable(
            "curl",
            &format!(
                "#!/bin/bash\nout=''; while [ $# -gt 1 ]; do [ \"$1\" = -o ] && out=$2; shift; done\n\
                 kit={}/${{1##*/}}.tgz\n[ -f \"$kit\" ] || exit 22\nmv \"$kit\" \"$out\"\n",
                env.root.join("served").display()
            ),
        );
        // The instance is Linux, which has sha256sum; a macOS test host has
        // only shasum, which takes the same check arguments. Look on the
        // starter's own PATH below, not this process's.
        let has_sha256sum = Command::new("sh")
            .args(["-c", "command -v sha256sum"])
            .env("PATH", "/usr/bin:/bin")
            .output()
            .is_ok_and(|out| out.status.success());
        if !has_sha256sum {
            env.executable("sha256sum", "#!/bin/sh\nexec shasum -a 256 \"$@\"\n");
        }
        let root = env.root.join("root/.local/state/gpu-run/job-1");
        let jobdir = env.root.join("workspace/gpu-run-job-1");
        Instance { env, root, jobdir }
    }

    /// Hand the kit to the fake server, as the MCP server would serve it.
    fn serve(&self, kit: &Kit) {
        let token = kit.url.rsplit('/').next().unwrap();
        fs::copy(
            &kit.path,
            self.env.root.join("served").join(format!("{token}.tgz")),
        )
        .unwrap();
    }

    fn run(&self, kit: &Kit, commit: &str) -> std::process::Output {
        self.run_with_home(kit, commit, Some(&self.env.home))
    }

    /// `run`, with HOME as given; onstart may run with none.
    fn run_with_home(&self, kit: &Kit, commit: &str, home: Option<&Path>) -> std::process::Output {
        // A two-second guard wait instead of the real minute.
        let script = localize(&self.env, &job(commit).starter(kit))
            .replace(&format!("-gt {GUARD_WAIT_SECONDS} ]"), "-gt 2 ]");
        let mut command = Command::new("bash");
        command
            .args(["-c", &script, "_"])
            .arg(self.env.root.join("guard"))
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.env.bin.display()));
        if let Some(home) = home {
            command.env("HOME", home);
        }
        command.output().unwrap()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }

    fn served(&self) -> usize {
        fs::read_dir(self.env.root.join("served")).unwrap().count()
    }

    fn guard(&self) -> Option<String> {
        fs::read_to_string(self.env.root.join("guard/state")).ok()
    }

    /// The job did not start: the reason waits in `$R.failed` for the CLI's
    /// `boot` request, nothing ran and the kit is gone.
    fn assert_failed(&self, out: &std::process::Output, reason: &str) {
        assert!(!out.status.success());
        let failed = fs::read_to_string(self.root.with_extension("failed")).unwrap();
        assert_eq!(failed, format!("{reason}\n"));
        assert!(self.read("started").is_empty(), "the job must not start");
        assert!(!self.root.with_extension("kit").exists());
    }
}

#[test]
fn the_starter_downloads_the_kit_once_unpacks_the_commit_and_starts_the_runner() {
    let instance = Instance::new(Some(GUARD_ARMED));
    let kit = publish(&instance.env, START_STUB);
    instance.serve(&kit);
    let out = instance.run(&kit, COMMIT);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        instance.read("started"),
        format!("start {} job-1 ", instance.root.display())
    );
    assert_eq!(
        fs::read_to_string(instance.jobdir.join("train.py")).unwrap(),
        "print(1)\n"
    );
    assert_eq!(instance.served(), 0, "the kit is used up");
    assert!(!instance.root.with_extension("kit").exists());
    // Onstart runs again when the instance restarts: the job is not started twice.
    fs::write(instance.root.join("started"), "").unwrap();
    instance.serve(&kit);
    assert!(instance.run(&kit, COMMIT).status.success());
    assert_eq!(instance.read("started"), "");
    assert_eq!(instance.served(), 1, "a restart downloads nothing");
}

#[test]
fn the_runner_gets_the_instance_home_even_when_onstart_has_none() {
    // The runner reads $HOME under `set -u`, and the state directory is
    // always under /root, so boot.sh sets HOME to match it.
    for home in [None, Some(Path::new("/nonexistent-home"))] {
        let instance = Instance::new(Some(GUARD_ARMED));
        let kit = publish(
            &instance.env,
            "mkdir \"$2\" && printf '%s' \"$HOME\" >\"$2/home\"\n",
        );
        instance.serve(&kit);
        let out = instance.run_with_home(&kit, COMMIT, home);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            instance.read("home"),
            format!("{}/root", instance.env.root.display())
        );
    }
}

#[test]
fn a_kit_in_an_existing_directory_leaves_its_mode_alone() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let dir = drop_in(&env).dir;
    fs::create_dir_all(&dir).unwrap();
    // A shared directory such as /tmp: world-writable and sticky.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o1777)).unwrap();
    let kit = publish(&env, START_STUB);
    let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o1777);
    let mode = fs::metadata(&kit.path).unwrap().permissions().mode() & 0o077;
    assert_eq!(mode, 0, "the kit itself stays private");
}

#[test]
fn a_provider_that_cannot_boot_jobs_takes_the_ssh_path() {
    let boot = || {
        LaunchPath::Boot(KitDrop {
            dir: "/srv/kits".into(),
            url: "https://gpu.example.com/job-kit".into(),
        })
    };
    assert_eq!(boot().for_provider(Provider::Vast), boot());
    for provider in Provider::ALL {
        if provider != Provider::Vast {
            assert_eq!(
                boot().for_provider(provider),
                LaunchPath::Ssh(SshReason::Provider)
            );
        }
    }
    assert_eq!(
        LaunchPath::Ssh(SshReason::LocalFolder).for_provider(Provider::Modal),
        LaunchPath::Ssh(SshReason::LocalFolder)
    );
}

#[test]
fn the_starter_waits_for_the_armed_guard_and_never_touches_it() {
    for guard in [None, Some("deadline=1\ntoken=t\npid=1\nstatus=retrying\n")] {
        let instance = Instance::new(guard);
        let kit = publish(&instance.env, START_STUB);
        instance.serve(&kit);
        let out = instance.run(&kit, COMMIT);
        instance.assert_failed(&out, "the expiry guard did not arm");
        assert_eq!(
            instance.served(),
            1,
            "nothing is downloaded before the guard arms"
        );
        assert_eq!(instance.guard().as_deref(), guard);
    }
}

#[test]
fn a_failed_download_is_a_failed_job_with_its_reason() {
    let instance = Instance::new(Some(GUARD_ARMED));
    let kit = publish(&instance.env, START_STUB);
    // The kit server refuses: the kit was already used, expired or never existed.
    let out = instance.run(&kit, COMMIT);
    instance.assert_failed(&out, "the job kit download failed");
    assert_eq!(instance.guard().as_deref(), Some(GUARD_ARMED));
}

#[test]
fn a_kit_of_another_commit_or_with_other_bytes_never_starts() {
    let instance = Instance::new(Some(GUARD_ARMED));
    let kit = publish(&instance.env, START_STUB);
    instance.serve(&kit);
    let other = "f".repeat(40);
    let out = instance.run(&kit, &other);
    instance.assert_failed(&out, &format!("the job kit is not commit {other}"));

    let instance = Instance::new(Some(GUARD_ARMED));
    let kit = publish(&instance.env, START_STUB);
    instance.serve(&kit);
    let token = kit.url.rsplit('/').next().unwrap();
    let served = instance
        .env
        .root
        .join("served")
        .join(format!("{token}.tgz"));
    let mut bytes = fs::read(&served).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&served, bytes).unwrap();
    let out = instance.run(&kit, COMMIT);
    instance.assert_failed(&out, "the job kit failed its checksum");
}

#[test]
fn a_runner_that_does_not_start_is_a_failed_job() {
    let instance = Instance::new(Some(GUARD_ARMED));
    let kit = publish(&instance.env, "exit 1\n");
    instance.serve(&kit);
    let out = instance.run(&kit, COMMIT);
    instance.assert_failed(&out, "the job runner did not start");
}

#[test]
fn the_boot_script_starts_the_guard_first_and_fits_the_onstart_limit() {
    use crate::vast::startup::{run_script, ONSTART_LIMIT};
    use crate::vast::Mode;
    let env = TestEnv::new();
    let code = code_archive(&env);
    // The longest URL the boot path accepts, in characters that do not
    // compress.
    let url = format!(
        "https://{}",
        &random_hex(MAX_KIT_URL).unwrap()[..MAX_KIT_URL - 8]
    );
    assert!(safe_url(&url));
    let drop = KitDrop {
        dir: env.root.join("kits"),
        url,
    };
    let run_id = format!("20261213T120000Z-b{}", random_hex(4).unwrap());
    let job = BootJob {
        run_id: &run_id,
        commit: COMMIT,
    };
    let boot = job.script();
    let contents = KitContents {
        code: &code,
        start: START_STUB,
        boot: &boot,
        commit: COMMIT,
    };
    let kit = Kit::publish(&drop, &contents, 2_000_000_000).unwrap();
    let deadline = jiff::Timestamp::from_second(4_102_444_800).unwrap();
    for mode in [Mode::Container, Mode::Vm] {
        let script = run_script(deadline, mode, Some(&job.starter_line(&kit))).unwrap();
        assert!(script.len() <= ONSTART_LIMIT, "{mode:?}: {}", script.len());
        let plain = crate::testing::unpack_onstart(&script);
        let guard = plain.find("guard.sh\" boot ").expect("the guard starts");
        let start = plain.find("setsid bash -c ").expect("the starter starts");
        assert!(guard < start, "the guard starts before the starter");
        assert!(
            plain.contains(&format!("exec bash \"$K/boot.sh\" {COMMIT}")),
            "the commit"
        );
        assert!(plain.contains(&format!("s={}; ", kit.sha256)));
        assert!(plain.contains("echo \"$s  $K/kit\" | sha256sum -c"));
        assert!(plain.contains("grep -sqx status=armed"), "the guard check");
        // Without a starter the script is what it was.
        let plain = crate::testing::unpack_onstart(&run_script(deadline, mode, None).unwrap());
        assert!(!plain.contains("setsid bash -c "));
    }
}
