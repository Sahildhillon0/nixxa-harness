//! The container fallback (D-175 to D-177): `nixxa-sandboxd` run inside a podman or docker
//! container instead of under bubblewrap.
//!
//! The daemon, its protocol and the client in [`crate::bwrap`] are the same; only the launcher
//! differs. The client runs `<engine> run --rm -i` with the workspace bound read-write at
//! `/workspace`, a static Linux build of the daemon bound read-only, a read-only root, no
//! network (`--network none`; the allowlist proxy's Unix socket directory is bound in exactly
//! as bubblewrap does it), every capability dropped, `no-new-privileges`, process, memory and
//! CPU limits, and the user who owns the workspace (with podman rootless, `--userns keep-id`
//! maps that user to itself). Paths the project policy protects are bound read-only over
//! themselves.
//!
//! This module only plans: it finds an engine that answers, checks the image is already on
//! the machine (Nixxa never pulls one), checks the daemon is a static Linux executable, builds
//! the `run` arguments, and removes containers left behind by a Nixxa that is gone. Starting
//! the container and speaking to the daemon is [`crate::bwrap`]'s job.
//!
//! The guarantees are weaker than bubblewrap's: the container shares the host kernel like
//! bubblewrap does, but the engine (a root daemon for rootful docker) is trusted too, and the
//! engine decides how the bind mounts behave (on macOS and Windows they cross a VM boundary).

use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The label every Nixxa container carries, so the reaper finds them.
pub const LABEL: &str = "nixxa.sandbox";
/// Container names start with this, then the pid of the Nixxa that started them.
const NAME_PREFIX: &str = "nixxa-sbx-";
/// `PATH` inside the container.
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// A container engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Podman,
    Docker,
}

impl Engine {
    /// In the order they are tried: podman first (rootless by default, no root daemon).
    pub const ALL: [Engine; 2] = [Engine::Podman, Engine::Docker];

    /// The command's name, also shown to the user.
    pub fn name(self) -> &'static str {
        match self {
            Engine::Podman => "podman",
            Engine::Docker => "docker",
        }
    }
}

/// A working engine and what to run in it. The harness fills it in from [`detect`]; this
/// module reads no config.
#[derive(Debug, Clone)]
pub struct Container {
    pub engine: Engine,
    /// The engine's command.
    pub program: PathBuf,
    /// The image the daemon runs in; it must already be on the machine.
    pub image: String,
    /// Whether the engine runs without root (podman rootless): then `--userns keep-id`.
    pub rootless: bool,
    /// Variables the engine's command gets (it needs `XDG_RUNTIME_DIR`, `DOCKER_HOST`, …); its
    /// environment is otherwise cleared. The container gets none of them.
    pub env: Vec<(String, OsString)>,
    /// `--cpus`.
    pub cpus: u32,
}

impl Container {
    /// The engine's command with the forwarded environment only.
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.env_clear().envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd.stdin(Stdio::null());
        cmd
    }

    /// What the backend is called: `container (podman)`.
    pub fn backend_name(&self) -> String {
        format!("container ({})", self.engine.name())
    }

    /// Fails unless the image is already on the machine.
    pub fn check_image(&self) -> Result<(), String> {
        let ok = self
            .command()
            .args(["image", "inspect", "--format", "{{.Id}}", &self.image])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            Ok(())
        } else {
            let engine = self.engine.name();
            Err(format!(
                "the container image {} isn't on this machine; get it with `{engine} pull {}` (Nixxa never pulls images itself)",
                self.image, self.image
            ))
        }
    }

    /// Removes the container named `name`, waiting for the engine. The daemon is PID 1 and
    /// ignores `SIGTERM`, so podman is told not to wait for it (docker's `rm -f` kills at once).
    pub fn remove(&self, name: &str) {
        let wait: &[&str] = match self.engine {
            Engine::Podman => &["-t", "0"],
            Engine::Docker => &[],
        };
        let _ =
            self.command().args(["rm", "-f"]).args(wait).arg(name).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }

    /// Removes Nixxa containers whose Nixxa (the pid in the name) isn't `running`: left by a
    /// crash. Containers of a Nixxa that still runs are never touched.
    pub fn reap(&self, running: &dyn Fn(u32) -> bool) {
        let Ok(out) = self
            .command()
            .args(["ps", "-a", "--filter", &format!("label={LABEL}"), "--format", "{{.Names}}"])
            .stderr(Stdio::null())
            .output()
        else {
            return;
        };
        for name in String::from_utf8_lossy(&out.stdout).lines() {
            if owner(name.trim()).is_some_and(|pid| !running(pid)) {
                self.remove(name.trim());
            }
        }
    }
}

/// The name of the `n`th container this Nixxa (pid `pid`) starts.
pub fn name(pid: u32, n: u64) -> String {
    format!("{NAME_PREFIX}{pid}-{n}")
}

/// The pid of the Nixxa that started the container called `name`.
fn owner(name: &str) -> Option<u32> {
    name.strip_prefix(NAME_PREFIX)?.split('-').next()?.parse().ok()
}

/// Finds the first engine (podman, then docker) that is installed and answers, with the image
/// on the machine. When none does, says why for each.
pub fn detect(
    search_path: &[PathBuf],
    env: Vec<(String, OsString)>,
    image: &str,
    cpus: u32,
) -> Result<Container, String> {
    let mut why = Vec::new();
    for engine in Engine::ALL {
        // Only absolute directories: an empty or relative `PATH` entry (`.`, a trailing `:`) means
        // the launch directory, and a `podman` planted in the project must never run on the host.
        let Some(program) = search_path
            .iter()
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(exe(engine.name())))
            .find(|p| p.is_file())
        else {
            why.push(format!("{} is not installed", engine.name()));
            continue;
        };
        let mut container =
            Container { engine, program, image: image.to_string(), rootless: false, env: env.clone(), cpus };
        let format = match engine {
            Engine::Podman => "{{.Host.Security.Rootless}}",
            Engine::Docker => "{{.ServerVersion}}",
        };
        let answer = container.command().args(["info", "--format", format]).stderr(Stdio::piped()).output();
        match answer {
            Ok(out) if out.status.success() => {
                container.rootless = engine == Engine::Podman && String::from_utf8_lossy(&out.stdout).trim() == "true";
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                let line = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no reason given");
                let line: String = line.trim().chars().take(160).collect();
                why.push(format!("{} doesn't answer ({line})", engine.name()));
                continue;
            }
            Err(err) => {
                why.push(format!("{} can't run ({err})", engine.name()));
                continue;
            }
        }
        match container.check_image() {
            Ok(()) => return Ok(container),
            Err(err) => why.push(err),
        }
    }
    Err(format!("no container engine works: {}", why.join("; ")))
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

/// Fails unless `path` is a 64-bit Linux executable with no dynamic loader: the daemon runs in
/// an image whose C library is unknown, so it must be static (D-176).
pub fn check_static_daemon(path: &Path) -> Result<(), String> {
    let mut file = std::fs::File::open(path).map_err(|err| format!("the sandbox daemon {}: {err}", path.display()))?;
    let bad = |why: &str| {
        Err(format!(
            "{} {why}; the container needs a static Linux build (see `nixxa-sandboxd-static` in the sandbox README)",
            path.display()
        ))
    };
    let mut header = [0u8; 64];
    if file.read_exact(&mut header).is_err() || header[..4] != *b"\x7fELF" {
        return bad("is not a Linux executable");
    }
    if header[4] != 2 || header[5] != 1 {
        return bad("is not a 64-bit little-endian executable");
    }
    let phoff = u64::from_le_bytes(header[0x20..0x28].try_into().unwrap_or_default());
    let phentsize = u64::from(u16::from_le_bytes([header[0x36], header[0x37]]));
    let phnum = u64::from(u16::from_le_bytes([header[0x38], header[0x39]]));
    if phentsize < 4 || phnum == 0 {
        return bad("has no program headers");
    }
    let mut table = vec![0u8; (phentsize * phnum) as usize];
    if file.seek(SeekFrom::Start(phoff)).is_err() || file.read_exact(&mut table).is_err() {
        return bad("has a broken program header table");
    }
    const PT_INTERP: u32 = 3;
    let dynamic = table
        .chunks(phentsize as usize)
        .any(|entry| u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]) == PT_INTERP);
    if dynamic {
        return bad("is linked dynamically");
    }
    Ok(())
}

/// One bind mount: a host path, where it appears, and whether it is read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    pub host: PathBuf,
    pub inside: String,
    pub read_only: bool,
}

impl Bind {
    /// The `--mount` value. Its fields are comma-separated and the engine reads quotes in them,
    /// so a path with a comma, a double quote or a line break is refused rather than quoted
    /// (podman and docker don't parse quoting the same way). Spaces, colons, `=` and single
    /// quotes are fine: `--mount` is one argument, split on commas and the first `=` only.
    pub fn spec(&self) -> Result<String, String> {
        let host = self.host.to_str().ok_or_else(|| format!("{} is not valid UTF-8", self.host.display()))?;
        for (what, value) in [("host path", host), ("path inside", self.inside.as_str())] {
            if value.is_empty() || value.contains([',', '"', '\n', '\r', '\0']) {
                return Err(format!(
                    "the container can't mount {value:?}: a {what} with a comma, double quote or line break can't be \
                     passed to the engine safely"
                ));
            }
        }
        let ro = if self.read_only { ",readonly" } else { "" };
        Ok(format!("type=bind,source={host},target={}{ro}", self.inside))
    }
}

/// Everything one `run` needs, worked out by the client.
#[derive(Debug, Clone)]
pub struct Run {
    pub name: String,
    /// The user (and group) commands run as: the workspace's owner.
    pub user: (u32, u32),
    /// Bind mounts, in order: the workspace, the protected paths, the daemon, the proxy.
    pub binds: Vec<Bind>,
    pub memory: u64,
    pub pids: u64,
    /// Where the daemon is inside the container (its entry point).
    pub daemon: String,
    /// Writable scratch mounts (`/tmp`, the terminal's home).
    pub tmpfs: Vec<String>,
}

impl Container {
    /// The engine arguments for `run`, after the program name.
    pub fn run_args(&self, run: &Run) -> Result<Vec<String>, String> {
        let mut args: Vec<String> =
            ["run", "--rm", "-i", "--name", &run.name, "--label", &format!("{LABEL}=1")].map(str::to_owned).into();
        args.extend(
            [
                "--hostname",
                "nixxa",
                "--network",
                "none",
                "--read-only",
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges",
                "--log-driver",
                "none",
                "--workdir",
                "/workspace",
            ]
            .map(str::to_owned),
        );
        args.extend(["--pids-limit".into(), run.pids.to_string()]);
        args.extend(["--memory".into(), run.memory.to_string(), "--memory-swap".into(), run.memory.to_string()]);
        // docker refuses more CPUs than the machine has, so a small machine gets what it has.
        let available = std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX));
        args.extend(["--cpus".into(), cpus_within(self.cpus, available).to_string()]);
        args.extend(["--user".into(), format!("{}:{}", run.user.0, run.user.1)]);
        if self.rootless {
            args.extend(["--userns".into(), "keep-id".into()]);
        }
        for dir in &run.tmpfs {
            args.extend(["--tmpfs".into(), format!("{dir}:rw,nosuid,nodev,mode=1777")]);
        }
        for var in [format!("PATH={PATH}"), "HOME=/tmp".into(), "LANG=C.UTF-8".into(), "TERM=dumb".into()] {
            args.extend(["--env".into(), var]);
        }
        for bind in &run.binds {
            args.extend(["--mount".into(), bind.spec()?]);
        }
        args.extend(["--entrypoint".into(), run.daemon.clone(), self.image.clone()]);
        Ok(args)
    }
}

/// `wanted` CPUs, but at least one and no more than the `available` ones.
fn cpus_within(wanted: u32, available: u32) -> u32 {
    wanted.min(available).max(1)
}

/// The user and group that own `path`: commands in the container run as them, so files they
/// write belong to the user. Windows has no such ids; the engine's VM maps the mount.
pub fn owner_of(path: &Path) -> (u32, u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).map_or((1000, 1000), |m| (m.uid(), m.gid()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        (1000, 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn podman(rootless: bool) -> Container {
        Container {
            engine: Engine::Podman,
            program: "podman".into(),
            image: "img:1".into(),
            rootless,
            env: Vec::new(),
            cpus: 2,
        }
    }

    fn run(binds: Vec<Bind>) -> Run {
        Run {
            name: name(7, 1),
            user: (1000, 100),
            binds,
            memory: 1024,
            pids: 64,
            daemon: "/.nixxa/nixxa-sandboxd".into(),
            tmpfs: vec!["/tmp".into()],
        }
    }

    fn bind(host: &str, inside: &str, read_only: bool) -> Bind {
        Bind { host: host.into(), inside: inside.into(), read_only }
    }

    /// The flag `flag` is followed by `value` somewhere in `args`.
    fn has(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    #[test]
    fn the_run_arguments_carry_every_restriction() {
        let args = podman(false).run_args(&run(vec![bind("/w", "/workspace", false)])).unwrap();
        assert_eq!(&args[..3], ["run", "--rm", "-i"]);
        assert!(has(&args, "--network", "none"), "{args:?}");
        assert!(args.contains(&"--read-only".to_string()));
        assert!(has(&args, "--cap-drop", "ALL"));
        assert!(has(&args, "--security-opt", "no-new-privileges"));
        assert!(has(&args, "--pids-limit", "64"));
        assert!(has(&args, "--memory", "1024") && has(&args, "--memory-swap", "1024"));
        assert!(has(&args, "--cpus", "2"));
        assert!(has(&args, "--user", "1000:100"));
        assert!(has(&args, "--label", "nixxa.sandbox=1"));
        assert!(has(&args, "--name", "nixxa-sbx-7-1"));
        assert!(has(&args, "--tmpfs", "/tmp:rw,nosuid,nodev,mode=1777"));
        assert!(has(&args, "--mount", "type=bind,source=/w,target=/workspace"));
        assert!(!args.contains(&"--userns".to_string()), "only rootless podman maps the user");
        assert_eq!(&args[args.len() - 3..], ["--entrypoint", "/.nixxa/nixxa-sandboxd", "img:1"], "image last");
        assert!(!args.iter().any(|a| a == "--privileged" || a.starts_with("--cap-add")));
    }

    #[test]
    fn rootless_podman_keeps_the_users_id() {
        let args = podman(true).run_args(&run(Vec::new())).unwrap();
        assert!(has(&args, "--userns", "keep-id"), "{args:?}");
    }

    #[test]
    fn read_only_binds_say_so() {
        assert_eq!(bind("/d", "/.nixxa/d", true).spec().unwrap(), "type=bind,source=/d,target=/.nixxa/d,readonly");
        assert_eq!(bind("/w", "/workspace", false).spec().unwrap(), "type=bind,source=/w,target=/workspace");
    }

    #[test]
    fn spaces_colons_and_single_quotes_stay_inside_one_field() {
        let spec = bind("/a b:c='d", "/workspace/x y:z", true).spec().unwrap();
        assert_eq!(spec, "type=bind,source=/a b:c='d,target=/workspace/x y:z,readonly");
        // Exactly four comma-separated fields: nothing in the path added one.
        assert_eq!(spec.split(',').count(), 4);
    }

    #[test]
    fn a_path_that_could_change_the_mount_spec_is_refused() {
        for host in ["/a,readonly=false", "/a\"b", "/a\nb", "/a,target=/etc"] {
            let err = bind(host, "/workspace", false).spec().unwrap_err();
            assert!(err.contains("can't be passed"), "{host:?}: {err}");
        }
        assert!(bind("/w", "/workspace/a,b", true).spec().is_err(), "the inside path too");
        // The whole run is refused, never started with a mount left out.
        assert!(podman(false).run_args(&run(vec![bind("/x,y", "/workspace", false)])).is_err());
    }

    #[test]
    fn container_names_carry_their_nixxas_pid() {
        assert_eq!(owner(&name(4242, 3)), Some(4242));
        assert_eq!(owner("someone-else"), None);
        assert_eq!(owner("nixxa-sbx-x-1"), None);
    }

    #[test]
    fn detection_says_why_when_no_engine_is_installed() {
        let empty = std::env::temp_dir().join(format!("nixxa-no-engines-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let err = detect(std::slice::from_ref(&empty), Vec::new(), "img", 1).unwrap_err();
        assert!(err.contains("podman is not installed") && err.contains("docker is not installed"), "{err}");
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn never_more_cpus_than_the_machine_has() {
        assert_eq!(cpus_within(2, 1), 1, "docker refuses `--cpus 2` on one CPU");
        assert_eq!(cpus_within(2, 8), 2);
        assert_eq!(cpus_within(0, 8), 1);
        let mut many = podman(false);
        many.cpus = u32::MAX;
        let args = many.run_args(&run(Vec::new())).unwrap();
        let cpus = args.windows(2).find(|w| w[0] == "--cpus").map(|w| w[1].parse::<usize>().unwrap()).unwrap();
        assert!(cpus <= std::thread::available_parallelism().unwrap().get(), "{cpus}");
    }

    #[test]
    fn an_engine_in_a_relative_path_entry_is_never_run() {
        // A relative `PATH` entry resolves against the launch directory, which the project owns.
        let rel = PathBuf::from(format!("nixxa-rel-engines-{}", std::process::id()));
        std::fs::create_dir_all(&rel).unwrap();
        std::fs::write(rel.join(exe("podman")), "").unwrap();
        std::fs::write(rel.join(exe("docker")), "").unwrap();
        let err = detect(&[rel.clone(), PathBuf::new()], Vec::new(), "img", 1).unwrap_err();
        let _ = std::fs::remove_dir_all(&rel);
        assert!(err.contains("podman is not installed") && err.contains("docker is not installed"), "{err}");
    }

    #[test]
    fn only_a_static_linux_executable_is_accepted_as_the_daemon() {
        let dir = std::env::temp_dir().join(format!("nixxa-elf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A minimal ELF64 header with one program header of type `ty`.
        let elf = |ty: u32| {
            let mut b = vec![0u8; 64 + 56];
            b[..4].copy_from_slice(b"\x7fELF");
            b[4] = 2;
            b[5] = 1;
            b[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
            b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
            b[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
            b[64..68].copy_from_slice(&ty.to_le_bytes());
            b
        };
        let path = dir.join("d");
        std::fs::write(&path, elf(1)).unwrap();
        assert_eq!(check_static_daemon(&path), Ok(()));
        std::fs::write(&path, elf(3)).unwrap();
        assert!(check_static_daemon(&path).unwrap_err().contains("dynamically"));
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        assert!(check_static_daemon(&path).unwrap_err().contains("not a Linux executable"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
