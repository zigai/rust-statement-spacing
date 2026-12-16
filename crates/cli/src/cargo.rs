#![cfg_attr(windows, allow(unsafe_code))]
use crate::cache::{self, Plan, ProbeContext};
use crate::protocol::{
    Collector, Diagnostics, LintResult, MAX_JSON_BYTES, handshake_compiler, handshake_identity,
};
use crate::workflow::Driver;
use crate::workspace::{canonical, digest, relative_path};
use crate::{Result, VERSION, failure, failure_with_source};
#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::future::poll_fn;
use std::io;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::result::Result as StdResult;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinHandle;
use tokio::{signal, time};

#[derive(Debug)]
pub(crate) struct Interrupted;

impl Display for Interrupted {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        return f.write_str("interrupted");
    }
}

impl StdError for Interrupted {}

static CANCELLATION: Mutex<Cancellation> = Mutex::new(Cancellation {
    interrupted: false,
    waiter: None,
});

struct Cancellation {
    interrupted: bool,
    waiter: Option<Waker>,
}

fn cancellation_state() -> MutexGuard<'static, Cancellation> {
    return CANCELLATION.lock().unwrap_or_else(PoisonError::into_inner);
}

#[derive(Debug, Clone)]
struct SharedIoError(std::sync::Arc<io::Error>);

impl std::fmt::Display for SharedIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        return self.0.fmt(f);
    }
}

impl std::error::Error for SharedIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        return self.0.source();
    }
}

static EXECUTOR: LazyLock<StdResult<Executor, SharedIoError>> = LazyLock::new(new_executor);

// The CLI owns this process-lifetime runtime and its single signal listener.
struct Executor {
    runtime: Runtime,
    _signals: JoinHandle<()>,
}

fn new_executor() -> StdResult<Executor, SharedIoError> {
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|error| return SharedIoError(std::sync::Arc::new(error)))?;

    let signals = {
        let _entered = runtime.enter();

        runtime.spawn(async {
            while signal::ctrl_c().await.is_ok() {
                let waiter = {
                    let mut state = cancellation_state();
                    state.interrupted = true;

                    state.waiter.take()
                };
                if let Some(waiter) = waiter {
                    waiter.wake();
                }
            }
        })
    };

    return Ok(Executor {
        runtime,
        _signals: signals,
    });
}

fn executor() -> Result<&'static Executor> {
    return EXECUTOR.as_ref().map_err(|error| {
        return failure_with_source("could not initialize process cancellation", error.clone());
    });
}

pub(crate) fn setup_cancellation() -> Result<()> {
    return executor().map(|_| ());
}

fn interrupted() -> bool {
    return cancellation_state().interrupted;
}

pub(crate) fn check_interrupted() -> Result<()> {
    if interrupted() {
        return Err(Interrupted.into());
    }
    return Ok(());
}

async fn cancellation() {
    poll_fn(|context| {
        let mut state = cancellation_state();
        if state.interrupted {
            return Poll::Ready(());
        }

        state.waiter = Some(context.waker().clone());
        return Poll::Pending;
    })
    .await;
}

pub(crate) fn lint_target(metadata: &Value) -> Result<PathBuf> {
    let directory = metadata
        .get("target_directory")
        .and_then(Value::as_str)
        .ok_or_else(|| return failure("cargo metadata did not report a target directory"))?;

    return Ok(Path::new(directory).join("statement-spacing"));
}

const LINT_REPOSITORY: &str = "https://github.com/zigai/rust-statement-spacing";

const GIT_ENVIRONMENT: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
];

#[derive(Clone)]
pub(crate) enum Library {
    Binary(PathBuf),
    Source { path: PathBuf, relocate: bool },
    Metadata,
    Git,
}

enum Attempt {
    Verified(Box<LintResult>),
    Stale,
}

fn random_hex() -> Result<String> {
    let mut random = [0_u8; 24];
    random_bytes(&mut random)?;

    let mut text = String::with_capacity(48);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in random {
        if let (Some(&hi), Some(&lo)) = (
            HEX.get(usize::from(byte >> 4)),
            HEX.get(usize::from(byte & 15)),
        ) {
            text.push(char::from(hi));
            text.push(char::from(lo));
        }
    }
    return Ok(text);
}

pub(crate) struct RunResult {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) code: i32,
}

fn tail(text: &str) -> &str {
    let start = text
        .char_indices()
        .rev()
        .nth(7999)
        .map_or(0, |(index, _)| return index);
    return text.get(start..).unwrap_or("");
}

fn decoded(bytes: &[u8]) -> String {
    // Python's text-mode communicate uses universal newline conversion.
    return String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
}

#[cfg(unix)]
fn terminate_group(pid: Pid, signal: Signal) -> io::Result<()> {
    match kill_process_group(pid, signal) {
        Ok(()) | Err(Errno::SRCH) => return Ok(()),
        Err(error) => return Err(error.into()),
    }
}

#[cfg(windows)]
struct JobObject {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl JobObject {
    fn new() -> Result<Self> {
        // SAFETY: CreateJobObjectW with null attributes creates an anonymous job object.
        let handle = unsafe {
            windows_sys::Win32::System::JobObjects::CreateJobObjectW(
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if handle.is_null() {
            return Err(failure(format!(
                "could not create Windows Job Object: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut info: windows_sys::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            // SAFETY: zeroing memory for C-compatible struct.
            unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags =
            windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: SetInformationJobObject sets limits on the valid job handle.
        let success = unsafe {
            windows_sys::Win32::System::JobObjects::SetInformationJobObject(
                handle,
                windows_sys::Win32::System::JobObjects::JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of_val(&info) as u32,
            )
        };
        if success == 0 {
            // SAFETY: handle is a valid job object handle created above.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
            return Err(failure(format!(
                "could not configure Windows Job Object: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(Self { handle })
    }

    fn assign(&self, process_handle: windows_sys::Win32::Foundation::HANDLE) -> Result<()> {
        // SAFETY: handle and process_handle are valid handles.
        let success = unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                self.handle,
                process_handle,
            )
        };
        if success == 0 {
            return Err(failure(format!(
                "could not assign child process to Windows Job Object: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn terminate(&self) -> Result<()> {
        // SAFETY: handle is a valid job object handle.
        let success =
            unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.handle, 1) };
        if success == 0 {
            return Err(failure(format!(
                "could not terminate Windows Job Object: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}
#[cfg(unix)]
fn random_bytes(buffer: &mut [u8]) -> io::Result<()> {
    use std::io::Read as _;
    return fs::File::open("/dev/urandom")?.read_exact(buffer);
}

#[cfg(windows)]
fn random_bytes(buffer: &mut [u8]) -> io::Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        #[link_name = "SystemFunction036"]
        fn rtl_gen_random(buffer: *mut u8, len: u32) -> u8;
    }
    // SAFETY: buffer is a valid mutable slice of bytes of length buffer.len().
    let success = unsafe { rtl_gen_random(buffer.as_mut_ptr(), buffer.len() as u32) };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    return Ok(());
}

#[cfg(windows)]
impl Drop for JobObject {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: CloseHandle closes the job object handle, triggering JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
        }
    }
}

fn prebuilt_library(path: &Path) -> Option<PathBuf> {
    // Source directories always go through Dylint/Cargo's incremental build.
    // An explicitly selected binary is the caller's responsibility to rebuild.
    if path.is_file()
        && path
            .extension()
            .and_then(|extension| return extension.to_str())
            .is_some_and(|extension| return matches!(extension, "so" | "dylib" | "dll"))
    {
        return Some(path.to_path_buf());
    }
    return None;
}

fn has_dylint_metadata(manifest_path: &Path) -> bool {
    if let Ok(content) = fs::read_to_string(manifest_path)
        && let Ok(value) = toml::from_str::<toml::Value>(&content)
    {
        return value
            .get("workspace")
            .and_then(|w| return w.get("metadata"))
            .and_then(|m| return m.get("dylint"))
            .is_some()
            || value
                .get("package")
                .and_then(|p| return p.get("metadata"))
                .and_then(|m| return m.get("dylint"))
                .is_some();
    }
    return false;
}

fn detect_toolchain(parent: &Path) -> Option<String> {
    for ancestor in parent.ancestors() {
        let toml_path = ancestor.join("rust-toolchain.toml");
        if let Ok(contents) = fs::read_to_string(&toml_path)
            && let Ok(value) = toml::from_str::<toml::Value>(&contents)
            && let Some(channel) = value
                .get("toolchain")
                .and_then(|t| return t.get("channel"))
                .and_then(toml::Value::as_str)
        {
            return Some(channel.to_owned());
        }

        let legacy_path = ancestor.join("rust-toolchain");
        if let Ok(contents) = fs::read_to_string(&legacy_path) {
            if let Ok(value) = toml::from_str::<toml::Value>(&contents)
                && let Some(channel) = value
                    .get("toolchain")
                    .and_then(|t| return t.get("channel"))
                    .and_then(toml::Value::as_str)
            {
                return Some(channel.to_owned());
            }

            if let Some(first_line) = contents.lines().next() {
                let trimmed = first_line.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with('[') {
                    return Some(trimmed.to_owned());
                }
            }
        }

        if ancestor.join("Cargo.toml").is_file()
            && let Ok(contents) = fs::read_to_string(ancestor.join("Cargo.toml"))
            && let Ok(value) = toml::from_str::<toml::Value>(&contents)
            && value.get("workspace").is_some()
        {
            break;
        }
    }

    return None;
}

fn normalize_toolchain(raw: &str) -> String {
    for arch in ["x86_64", "aarch64", "i686", "armv7", "riscv64", "powerpc64"] {
        let pattern = format!("-{arch}-");
        if let Some(index) = raw.find(&pattern) {
            return raw.get(..index).unwrap_or(raw).to_owned();
        }
    }

    return raw.to_owned();
}

impl Driver {
    pub(crate) fn run(
        &mut self,
        args: Vec<String>,
        cwd: &Path,
        env: Option<&BTreeMap<String, Option<String>>>,
        require_success: bool,
    ) -> Result<RunResult> {
        let executor = executor()?;

        check_interrupted()?;

        let (program, rest) = args
            .split_first()
            .ok_or_else(|| return failure("empty command"))?;

        let started = Instant::now();
        let result = executor.runtime.block_on(async {
            #[cfg(windows)]
            let job = JobObject::new()?;
            #[cfg(windows)]
            let mut command = if Path::new(program)
                .extension()
                .is_some_and(|ext| return ext.eq_ignore_ascii_case("py"))
            {
                let python_bin = env::var("PYTHON").unwrap_or_else(|_| return "python".to_string());
                let mut cmd = Command::new(python_bin);
                cmd.arg("-S");
                cmd.arg(program);
                cmd
            } else {
                Command::new(program)
            };
            #[cfg(not(windows))]
            let mut command = Command::new(program);
            command
                .args(rest)
                .current_dir(cwd)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(unix)]
            command.process_group(0);

            for (name, value) in env.into_iter().flatten() {
                if let Some(value) = value {
                    command.env(name, value);
                } else {
                    command.env_remove(name);
                }
            }

            let mut child = command.spawn().map_err(|error| {
                return failure_with_source(format!("could not execute {program}"), error);
            })?;
            #[cfg(unix)]
            let pid = child
                .id()
                .and_then(|id| return i32::try_from(id).ok())
                .and_then(Pid::from_raw)
                .ok_or_else(|| return failure("spawned command has no process ID"))?;
            #[cfg(windows)]
            {
                let handle = child
                    .raw_handle()
                    .ok_or_else(|| failure("spawned command has no process handle"))?;
                job.assign(handle as windows_sys::Win32::Foundation::HANDLE)?;
            }
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| return failure("spawned command has no stdout pipe"))?;

            let mut stderr = child
                .stderr
                .take()
                .ok_or_else(|| return failure("spawned command has no stderr pipe"))?;

            let mut out = Vec::new();
            let mut err = Vec::new();
            let status = {
                let communication = async {
                    let (status, out_result, err_result) = tokio::join!(
                        child.wait(),
                        stdout.read_to_end(&mut out),
                        stderr.read_to_end(&mut err)
                    );

                    return Ok::<_, io::Error>((status?, out_result?, err_result?));
                };

                tokio::pin!(communication);
                let outcome = tokio::select! {
                    biased;
                    () = cancellation() => None,
                    result = &mut communication => Some(result),
                    () = time::sleep(Duration::from_secs(self.options.timeout)) => None,
                };

                cancellation_state().waiter = None;

                if let Some(result) = outcome {
                    result
                        .map_err(|error| {
                            return failure_with_source(
                                format!("could not execute {program}"),
                                error,
                            );
                        })?
                        .0
                } else {
                    #[cfg(unix)]
                    {
                        let signal_error = terminate_group(pid, Signal::TERM).err();

                        if time::timeout(Duration::from_secs(3), &mut communication)
                            .await
                            .is_err()
                        {
                            let kill_error = terminate_group(pid, Signal::KILL).err();
                            // Reap the child and drain both pipes, including inherited descendant pipes.
                            communication.await.map_err(|error| {
                                return failure_with_source(
                                    "could not reap terminated command",
                                    error,
                                );
                            })?;

                            if let Some(error) = kill_error {
                                return Err(failure(format!(
                                    "could not terminate command: {error}"
                                )));
                            }
                        }

                        if interrupted() {
                            return Err(Interrupted.into());
                        }

                        if let Some(error) = signal_error {
                            return Err(failure(format!("could not terminate command: {error}")));
                        }
                        return Err(failure(format!(
                            "command timed out and was terminated: {}",
                            args.join(" ")
                        )));
                    }
                    #[cfg(windows)]
                    {
                        let term_result = job.terminate();
                        communication.await.map_err(|error| {
                            return failure_with_source("could not reap terminated command", error);
                        })?;
                        if interrupted() {
                            return Err(Interrupted.into());
                        }
                        term_result?;
                        return Err(failure(format!(
                            "command timed out and was terminated: {}",
                            args.join(" ")
                        )));
                    }
                }
            };

            return Ok(RunResult {
                stdout: decoded(&out),
                stderr: decoded(&err),
                #[cfg(unix)]
                code: status
                    .code()
                    .unwrap_or_else(|| return -status.signal().unwrap_or(1)),
                #[cfg(windows)]
                code: status.code().unwrap_or(1),
            });
        })?;
        self.report
            .get_mut("commands")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| return failure("invalid command report"))?
            .push(json!({
                "argv": args, "cwd": cwd, "exit": result.code,
                "seconds": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
                "stderr_tail": tail(&result.stderr),
            }));

        if require_success && result.code != 0 {
            return Err(failure(format!(
                "{} failed:\n{}\n{}",
                args.join(" "),
                tail(&result.stderr),
                tail(&result.stdout)
            )));
        }

        check_interrupted()?;

        return Ok(result);
    }

    pub(crate) fn formatter_cargo(&self) -> Vec<String> {
        return vec![
            self.options.cargo.clone(),
            format!("+{}", self.toolchain.as_deref().unwrap_or("")),
        ];
    }

    pub(crate) fn locate(&mut self) -> Result<PathBuf> {
        let cwd = env::current_dir()?;
        let mut manifest = cwd.join(&self.options.manifest_path);
        if !manifest.exists() {
            if self.options.manifest_path == "Cargo.toml"
                && let Some(parent) = cwd
                    .ancestors()
                    .skip(1)
                    .find(|parent| return parent.join("Cargo.toml").is_file())
            {
                manifest = parent.join("Cargo.toml");
            }

            if !manifest.exists() {
                return Err(failure(format!(
                    "Cargo manifest does not exist: {}",
                    manifest.display()
                )));
            }
        }

        manifest = canonical(&manifest)?;
        let parent = manifest
            .parent()
            .ok_or_else(|| return failure("Cargo manifest has no parent directory"))?;

        if self.toolchain.as_ref().is_none_or(String::is_empty) {
            if let Some(detected) = detect_toolchain(parent) {
                self.toolchain = Some(detected);
            } else {
                let active = self.run(
                    vec!["rustup".into(), "show".into(), "active-toolchain".into()],
                    parent,
                    None,
                    true,
                )?;
                self.toolchain = active
                    .stdout
                    .split_whitespace()
                    .next()
                    .map(normalize_toolchain);

                if self.toolchain.is_none() {
                    return Err(failure(
                        "could not identify the project's canonical Rust toolchain",
                    ));
                }
            }
        }

        let mut args = self.formatter_cargo();
        args.extend([
            "locate-project".into(),
            "--workspace".into(),
            "--message-format=json".into(),
            "--manifest-path".into(),
            manifest.to_string_lossy().into_owned(),
        ]);
        let result = self.run(args, parent, None, true)?;
        let value: Value = serde_json::from_str(&result.stdout).map_err(|error| {
            return failure_with_source("invalid cargo locate-project output", error);
        })?;
        let root_manifest = value
            .get("root")
            .and_then(Value::as_str)
            .ok_or_else(|| return failure("invalid cargo locate-project output"))?;

        let root = canonical(
            Path::new(root_manifest)
                .parent()
                .ok_or_else(|| return failure("invalid cargo locate-project output"))?,
        )?;

        if let Some(map) = self.report.as_object_mut() {
            map.insert("workspace".into(), json!(root));
        }

        return Ok(root);
    }

    pub(crate) fn identity(&mut self, root: &Path) -> Result<Value> {
        let mut args = self.formatter_cargo();
        args.push("--version".into());
        let cargo = self.run(args, root, None, true)?.stdout.trim().to_owned();
        let mut args = self.formatter_cargo();
        args.extend(["fmt".into(), "--version".into()]);
        let rustfmt = self.run(args, root, None, true)?.stdout.trim().to_owned();

        if cargo.is_empty() || rustfmt.is_empty() {
            return Err(failure("formatter identity could not be established"));
        }
        return Ok(json!({"toolchain": self.toolchain, "cargo": cargo, "rustfmt": rustfmt}));
    }

    pub(crate) fn fmt(&mut self, root: &Path, write: bool) -> Result<()> {
        let mut args = self.formatter_cargo();
        // Run from the workspace root without --all or --manifest-path: --all also formats
        // path dependencies outside the workspace (such as excluded vendored crates), and
        // --manifest-path makes cargo fmt skip the members of a virtual workspace.
        args.push("fmt".into());

        if !write {
            args.extend(["--".into(), "--check".into()]);
        }

        let result = self.run(args, root, None, false)?;
        if result.code != 0 {
            let message = if write {
                "initial formatting failed"
            } else {
                "cargo fmt rejected the candidate"
            };

            return Err(failure(format!(
                "{message}; nothing is silently reformatted:\n{}\n{}",
                tail(&result.stdout),
                tail(&result.stderr)
            )));
        }
        return Ok(());
    }

    pub(crate) fn metadata(&mut self, root: &Path, locked: bool) -> Result<Value> {
        let mut args = self.formatter_cargo();
        args.extend(["metadata".into(), "--no-deps".into()]);

        if locked {
            args.push("--locked".into());
        }

        args.extend([
            "--format-version=1".into(),
            "--manifest-path".into(),
            root.join("Cargo.toml").to_string_lossy().into_owned(),
        ]);

        return Ok(serde_json::from_str(
            &self.run(args, root, None, true)?.stdout,
        )?);
    }

    /// Resolves the lint library once per run, so every compiler run and the
    /// cache key describe the same library.
    ///
    /// # Errors
    ///
    /// Fails when a selected library path cannot be resolved.
    pub(crate) fn resolve_library(&self, root: &Path) -> Result<Library> {
        if let Some(library) = &self.options.library_path {
            let library = canonical(Path::new(library))?;

            return Ok(prebuilt_library(&library).map_or(
                Library::Source {
                    path: library,
                    relocate: true,
                },
                Library::Binary,
            ));
        }

        if has_dylint_metadata(&root.join("Cargo.toml")) {
            return Ok(Library::Metadata);
        }

        // Cargo Dylint runs in the workspace root, so a relative selection
        // resolves there, whichever directory the CLI was started from.
        let env_path = env::var_os("STATEMENT_SPACING_LINT_PATH")
            .or_else(|| return env::var_os("STATEMENT_SPACING_LIBRARY_PATH"))
            .map(|path| return canonical(&root.join(path)))
            .transpose()?;

        let local_lint = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .map(|p| return p.join("lint"))
            .filter(|p| return p.join("Cargo.toml").is_file());

        let Some(path) = env_path.or(local_lint) else {
            return Ok(Library::Git);
        };
        let path = canonical(&path)?;

        if let Some(prebuilt) = prebuilt_library(&path) {
            return Ok(Library::Binary(prebuilt));
        }
        return Ok(Library::Source {
            path,
            relocate: false,
        });
    }

    pub(crate) fn lint(
        &mut self,
        root: &Path,
        temporary: &Path,
        target: &Path,
        label: &str,
        original_root: &Path,
        packages: &BTreeSet<&str>,
        cache: Option<&ProbeContext<'_>>,
    ) -> Result<LintResult> {
        if let Some(cache) = cache {
            let attempt = self.lint_once(
                root,
                &temporary.join(format!("{label}-probes")),
                target,
                label,
                original_root,
                packages,
                Some(cache),
            )?;

            if let Attempt::Verified(result) = attempt {
                return Ok(*result);
            }

            // A reused unit lacks a valid cached probe, so its findings are
            // unknown: discard the store and rerun every unit under a run id
            // Cargo has not seen, which seeds probes for the next pass.
            cache.store.advance()?;

            let attempt = self.lint_once(
                root,
                &temporary.join(format!("{label}-retry-probes")),
                target,
                label,
                original_root,
                packages,
                Some(cache),
            )?;

            if let Attempt::Verified(result) = attempt {
                return Ok(*result);
            }
        }

        let probes = if cache.is_some() {
            temporary.join(format!("{label}-uncached-probes"))
        } else {
            temporary.join(format!("{label}-probes"))
        };
        return match self.lint_once(root, &probes, target, label, original_root, packages, None)? {
            Attempt::Verified(result) => Ok(*result),
            Attempt::Stale => Err(failure(
                "statement_spacing reused cached results without a probe cache",
            )),
        };
    }

    fn lint_once(
        &mut self,
        root: &Path,
        probes: &Path,
        target: &Path,
        label: &str,
        original_root: &Path,
        packages: &BTreeSet<&str>,
        cache: Option<&ProbeContext<'_>>,
    ) -> Result<Attempt> {
        fs::create_dir_all(probes)?;

        let invocation = random_hex()?;
        let run_id = cache.map_or_else(
            || return invocation.clone(),
            |cache| return cache.store.run_id(),
        );

        let mut env = BTreeMap::<String, Option<String>>::new();
        env.extend([
            (
                "STATEMENT_SPACING_WORKSPACE".into(),
                Some(root.to_string_lossy().into_owned()),
            ),
            ("STATEMENT_SPACING_RUN_ID".into(), Some(run_id.clone())),
            (
                "STATEMENT_SPACING_INVOCATION_ID".into(),
                Some(invocation.clone()),
            ),
            (
                "STATEMENT_SPACING_PROBE_DIR".into(),
                Some(probes.to_string_lossy().into_owned()),
            ),
            (
                "CARGO_TARGET_DIR".into(),
                Some(target.to_string_lossy().into_owned()),
            ),
            ("CARGO_TERM_COLOR".into(), Some("never".into())),
        ]);

        if self.options.offline {
            env.insert("CARGO_NET_OFFLINE".into(), Some("true".into()));
        }

        // Ambient Git overrides would let build scripts in the replica reach
        // the original repository instead of the replica's private one.
        if root != original_root {
            for name in GIT_ENVIRONMENT {
                env.insert(name.into(), None);
            }
        }

        let library = self
            .library
            .clone()
            .ok_or_else(|| return failure("the lint library was not resolved"))?;

        let mut args = vec![self.options.cargo.clone(), "dylint".into()];
        match library {
            Library::Binary(path) => {
                args.extend(["--lib-path".into(), path.to_string_lossy().into_owned()]);
            }
            Library::Source { path, relocate } => {
                let path = if relocate {
                    path.strip_prefix(original_root).map_or_else(
                        |_| return path.clone(),
                        |relative| return root.join(relative),
                    )
                } else {
                    path
                };
                args.extend(["--path".into(), path.to_string_lossy().into_owned()]);
            }
            Library::Metadata => args.push("--all".into()),
            Library::Git => args.extend([
                "--git".into(),
                LINT_REPOSITORY.into(),
                "--pattern".into(),
                "lint".into(),
            ]),
        }

        let binary_identity = args
            .iter()
            .position(|arg| return arg == "--lib-path")
            .and_then(|index| return args.get(index + 1))
            .map(|path| -> Result<Value> {
                return Ok(json!({"path": path, "sha256": digest(&fs::read(path)?)}));
            })
            .transpose()?;

        if let Some(identity) = &binary_identity {
            if self
                .report
                .get("library_binary")
                .is_some_and(|previous| return previous != identity)
            {
                return Err(failure(
                    "Dylint library binary changed between verification runs",
                ));
            }

            self.set_report("library_binary", identity.clone());
        }

        if packages.is_empty() {
            args.push("--workspace".into());
        } else {
            for package in packages {
                args.extend(["-p".into(), (*package).into()]);
            }
        }

        args.extend([
            "--".into(),
            "--all-targets".into(),
            "--locked".into(),
            "--message-format=json".into(),
            "--manifest-path".into(),
            root.join("Cargo.toml").to_string_lossy().into_owned(),
        ]);

        if self.options.all_features {
            args.push("--all-features".into());
        }

        if self.options.no_default_features {
            args.push("--no-default-features".into());
        }

        if !self.options.features.is_empty() {
            args.extend(["--features".into(), self.options.features.join(",")]);
        }

        if let Some(target) = &self.options.target {
            args.extend(["--target".into(), target.clone()]);
        }

        let result = self.run(args, root, Some(&env), false)?;

        if let Some(identity) = binary_identity {
            let path = identity
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| return failure("missing library binary path"))?;

            if identity.get("sha256").and_then(Value::as_str)
                != Some(digest(&fs::read(path)?).as_str())
            {
                return Err(failure("Dylint library binary changed during verification"));
            }
        }

        let mut collector = Collector::new(
            root,
            label == "initial" && root != original_root,
            cache.map(|cache| return &cache.store.members),
        );
        collector.read(&result.stdout)?;

        // Without every unit identified, skipped units cannot be accounted for.
        if cache.is_some() && collector.malformed_units() {
            return Ok(Attempt::Stale);
        }

        if !collector.errors().is_empty() {
            return Err(failure(format!(
                "compilation produced non-statement_spacing errors: {}",
                collector
                    .errors()
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            )));
        }

        let mut paths = fs::read_dir(probes)?
            .map(|entry| return entry.map(|entry| return entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        paths.retain(|path| {
            return path
                .extension()
                .is_some_and(|extension| return extension == "json");
        });
        paths.sort();

        let mut handshakes = Vec::new();

        for path in paths {
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_file() || metadata.len() > MAX_JSON_BYTES {
                return Err(failure("invalid Dylint handshake file"));
            }

            let data: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
            self.accept_handshake(&data, &run_id)?;
            handshakes.push(data);
        }

        let fresh_count = handshakes.len();
        let mut update = None;

        if let Some(cache) = cache {
            let compiler = self
                .report
                .get("library")
                .and_then(|library| return library.get("compiler"))
                .and_then(Value::as_str);

            match cache::plan(
                cache,
                root,
                collector.units(),
                &handshakes,
                &invocation,
                compiler,
                packages.is_empty(),
            )? {
                Plan::Stale => return Ok(Attempt::Stale),
                Plan::Ready {
                    reused,
                    update: planned,
                } => {
                    for data in &reused {
                        self.accept_handshake(data, &run_id)?;
                    }

                    handshakes.extend(reused);
                    update = planned;
                }
            }
        }

        if handshakes.is_empty() {
            return Err(failure(format!(
                "statement_spacing did not report a fresh compiler run. Configure its Dylint metadata or pass --library-path; cached diagnostics are not accepted as verification.\n{}",
                tail(&result.stderr)
            )));
        }

        for data in handshakes.get(fresh_count..).unwrap_or_default() {
            for diagnostic in data
                .get("diagnostics")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice)
            {
                if collector.replay(diagnostic).is_err() {
                    return Ok(Attempt::Stale);
                }
            }
        }

        // An aborted or failed build skipped units, so neither tier may keep it.
        let cacheable = cache::run_cacheable(
            result.code,
            collector.build_succeeded(),
            collector.malformed_units(),
            &handshakes,
        );

        let Diagnostics {
            findings,
            edits,
            artifacts,
        } = collector.finish()?;

        if result.code != 0 && findings.is_empty() {
            return Err(failure(format!(
                "Dylint failed without actionable statement_spacing diagnostics:\n{}",
                tail(&result.stderr)
            )));
        }

        let mut files = BTreeSet::new();
        let mut token_hashes = BTreeMap::new();
        let mut skipped_boundaries = 0_u64;

        for data in &handshakes {
            let hashes = data
                .get("token_hashes")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    return failure("Dylint handshake lacks source token fingerprints");
                })?;

            if let Some(names) = data.get("files") {
                for name in names
                    .as_array()
                    .ok_or_else(|| return failure("invalid Dylint handshake files"))?
                {
                    let name = name
                        .as_str()
                        .ok_or_else(|| return failure("invalid Dylint handshake source path"))?;

                    let (_, relative) = relative_path(root, Path::new(name))?;
                    let fingerprint = hashes
                        .get(name)
                        .and_then(Value::as_str)
                        .filter(|value| return cache::is_digest(value))
                        .ok_or_else(|| {
                            return failure(format!(
                                "invalid/missing source token fingerprint for {relative}"
                            ));
                        })?;

                    if token_hashes
                        .get(&relative)
                        .is_some_and(|previous| return previous != fingerprint)
                    {
                        return Err(failure(format!(
                            "target-specific token fingerprints disagree for {relative}"
                        )));
                    }

                    token_hashes.insert(relative.clone(), fingerprint.to_owned());
                    files.insert(relative);
                }
            }

            let skipped = match data.get("skipped_boundaries") {
                Some(value) => value
                    .as_u64()
                    .ok_or_else(|| return failure("invalid Dylint handshake skipped boundaries"))?,
                None => 0,
            };

            skipped_boundaries = skipped_boundaries
                .checked_add(skipped)
                .ok_or_else(|| return failure("invalid Dylint handshake skipped boundaries"))?;
        }

        if edits
            .iter()
            .any(|edit| return !token_hashes.contains_key(&edit.relative))
        {
            return Err(failure(
                "a suggested edit lacks a checked source token fingerprint",
            ));
        }
        return Ok(Attempt::Verified(Box::new(LintResult {
            findings,
            edits,
            checked_files: files.into_iter().collect(),
            artifacts,
            run_id,
            skipped_boundaries,
            cacheable,
            token_hashes,
            pending_probes: update.filter(|_| return cacheable),
        })));
    }

    fn accept_handshake(&mut self, data: &Value, run_id: &str) -> Result<()> {
        if !handshake_identity(data, run_id) {
            return Err(failure(
                "Dylint handshake identity or run nonce did not match",
            ));
        }

        let compiler = handshake_compiler(data).ok_or_else(|| {
            return failure("Dylint handshake lacks compiler identity; rebuild the lint library");
        })?;

        let library_identity = json!({"version": VERSION, "compiler": compiler});
        if self
            .report
            .get("library")
            .is_some_and(|previous| return previous != &library_identity)
        {
            return Err(failure(
                "Dylint library identity changed between compiler runs",
            ));
        }

        self.set_report("library", library_identity);
        return Ok(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_toolchain_names_with_target_triples() {
        assert_eq!(
            normalize_toolchain("1.97.1-x86_64-unknown-linux-gnu"),
            "1.97.1"
        );
        assert_eq!(
            normalize_toolchain("stable-x86_64-unknown-linux-gnu"),
            "stable"
        );
        assert_eq!(
            normalize_toolchain("nightly-2026-05-28-x86_64-unknown-linux-gnu"),
            "nightly-2026-05-28"
        );
        assert_eq!(normalize_toolchain("1.96.0-aarch64-apple-darwin"), "1.96.0");
        assert_eq!(
            normalize_toolchain("1.97.1-x86_64-pc-windows-msvc"),
            "1.97.1"
        );
        assert_eq!(normalize_toolchain("1.97.1"), "1.97.1");
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn detects_channel_from_toolchain_toml() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("rust-toolchain.toml");
        fs::write(&path, "[toolchain]\nchannel = \"1.97.1\"\n")?;

        assert_eq!(detect_toolchain(temp.path()), Some("1.97.1".to_owned()));
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn detects_presence_of_dylint_metadata() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("Cargo.toml");
        fs::write(
            &path,
            "[workspace]\n[workspace.metadata.dylint]\nlibraries = []\n",
        )?;
        assert!(has_dylint_metadata(&path));

        fs::write(&path, "[workspace]\nmembers = []\n")?;
        assert!(!has_dylint_metadata(&path));
        return Ok(());
    }
}
