use crate::protocol::MAX_JSON_BYTES;
use crate::{Result, failure, failure_with_source};
use globset::{GlobBuilder, GlobMatcher};
#[cfg(unix)]
use rustix::fs::{Mode, OFlags, open};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
#[cfg(windows)]
use std::os::windows::fs::symlink_file;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::{str, thread};

const IGNORED_DIRS: [&str; 6] = [
    ".git",
    "target",
    ".statement-spacing",
    "__pycache__",
    ".venv",
    "node_modules",
];

#[derive(Clone, Debug)]
struct GitIgnoreRule {
    matcher: GlobMatcher,
    anchored: bool,
    must_be_dir: bool,
    negated: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct GitIgnore {
    base: PathBuf,
    rules: Vec<GitIgnoreRule>,
}

impl GitIgnore {
    pub(crate) fn parse(base: PathBuf, content: &str) -> Self {
        let mut rules = Vec::new();
        for line in content.lines() {
            let trimmed = line.trim_end();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }

            let (negated, pattern) = trimmed.strip_prefix('!').map_or_else(
                || {
                    return trimmed
                        .strip_prefix(r"\!")
                        .or_else(|| return trimmed.strip_prefix(r"\#"))
                        .map_or((false, trimmed), |rest| return (false, rest));
                },
                |rest| return (true, rest),
            );

            if pattern.is_empty() {
                continue;
            }

            let (must_be_dir, pattern) = pattern
                .strip_suffix('/')
                .map_or((false, pattern), |rest| return (true, rest));

            if pattern.is_empty() {
                continue;
            }

            let (anchored, pattern) = pattern.strip_prefix('/').map_or_else(
                || return (pattern.contains('/'), pattern),
                |rest| return (true, rest),
            );

            if let Ok(glob) = GlobBuilder::new(pattern).literal_separator(true).build() {
                rules.push(GitIgnoreRule {
                    matcher: glob.compile_matcher(),
                    anchored,
                    must_be_dir,
                    negated,
                });
            }
        }

        return Self { base, rules };
    }

    pub(crate) fn matches(&self, relative_path: &Path, is_dir: bool) -> Option<bool> {
        let path_in_base = relative_path.strip_prefix(&self.base).ok()?;
        let path_str = path_in_base.to_str()?.replace('\\', "/");
        let file_name = path_in_base
            .file_name()
            .and_then(|name| return name.to_str());

        let mut matched = None;

        for rule in &self.rules {
            if rule.must_be_dir && !is_dir {
                continue;
            }

            let is_match = if rule.anchored {
                rule.matcher.is_match(&path_str)
            } else if let Some(file_name) = file_name {
                rule.matcher.is_match(file_name)
            } else {
                false
            };

            if is_match {
                matched = Some(!rule.negated);
            }
        }

        return matched;
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct GitIgnoreStack {
    ignores: Vec<GitIgnore>,
    prefix: PathBuf,
}

impl GitIgnoreStack {
    pub(crate) fn external(root: &Path) -> Result<Self> {
        let mut stack = Self::default();
        let configured = Command::new("git")
            .args(["config", "--null", "--path", "--get", "core.excludesFile"])
            .current_dir(root)
            .output()?;

        let global = match configured.status.code() {
            Some(0) => Some(PathBuf::from(
                str::from_utf8(&configured.stdout)?.trim_end_matches('\0'),
            )),
            Some(1) => env::var_os("XDG_CONFIG_HOME")
                .filter(|path| return !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    return env::var_os("HOME")
                        .map(|home| return PathBuf::from(home).join(".config"));
                })
                .map(|config| return config.join("git/ignore")),
            _ => {
                return Err(failure(format!(
                    "cannot resolve Git excludes: {}",
                    String::from_utf8_lossy(&configured.stderr).trim()
                )));
            }
        };

        let metadata = Command::new("git")
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-path",
                "info/exclude",
            ])
            .current_dir(root)
            .output()?;
        let (repository, exclude) = if metadata.status.success() {
            let output = str::from_utf8(&metadata.stdout)?;
            let mut paths = output.lines();
            let repository = PathBuf::from(
                paths
                    .next()
                    .ok_or_else(|| return failure("missing Git repository root"))?,
            );
            let exclude = PathBuf::from(
                paths
                    .next()
                    .ok_or_else(|| return failure("missing Git info/exclude path"))?,
            );

            (repository, Some(exclude))
        } else if metadata.status.code() == Some(128) {
            (root.to_path_buf(), None)
        } else {
            return Err(failure(format!(
                "cannot resolve Git info/exclude: {}",
                String::from_utf8_lossy(&metadata.stderr).trim()
            )));
        };
        stack.prefix = root.strip_prefix(&repository)?.to_path_buf();
        if let Some(path) = global.filter(|path| return !path.as_os_str().is_empty()) {
            stack.push_file(PathBuf::new(), &repository.join(path))?;
        }

        if let Some(path) = exclude {
            stack.push_file(PathBuf::new(), &path)?;
        }

        let mut directory = repository.clone();

        for component in stack.prefix.clone().components() {
            stack.push_file(
                directory.strip_prefix(&repository)?.to_path_buf(),
                &directory.join(".gitignore"),
            )?;
            directory.push(component);
        }

        return Ok(stack);
    }

    fn push_file(&mut self, base: PathBuf, path: &Path) -> Result<()> {
        match fs::read_to_string(path) {
            Ok(content) => self.ignores.push(GitIgnore::parse(base, &content)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        return Ok(());
    }

    fn push_dir(&mut self, root: &Path, dir: &Path) {
        let Ok(relative) = dir.strip_prefix(root) else {
            return;
        };

        // Git metadata is deliberately absent from replicas. Nested ignore
        // files must therefore apply equally with and without a .git marker.
        let gitignore_path = dir.join(".gitignore");

        if let Ok(content) = fs::read_to_string(&gitignore_path) {
            self.ignores
                .push(GitIgnore::parse(self.prefix.join(relative), &content));
        }
    }

    pub(crate) fn is_ignored(&self, relative: &Path, is_dir: bool) -> bool {
        let mut ignored = false;
        let relative = self.prefix.join(relative);

        for gitignore in &self.ignores {
            if let Some(state) = gitignore.matches(&relative, is_dir) {
                ignored = state;
            }
        }

        return ignored;
    }

    fn is_path_or_parent_ignored(&self, root: &Path, relative: &Path) -> Result<bool> {
        let mut stack = self.clone();
        let mut current = PathBuf::new();
        let mut components = relative.components().peekable();

        while let Some(component) = components.next() {
            let directory = root.join(&current);
            assert_no_symlink(root, &directory)?;
            stack.push_dir(root, &directory);
            current.push(component);
            if stack.is_ignored(&current, components.peek().is_some()) {
                return Ok(true);
            }
        }

        return Ok(false);
    }
}

fn git(args: &[&OsStr]) -> Result<String> {
    let output = Command::new("git").args(args).output()?;
    if !output.status.success() {
        return Err(failure(format!(
            "git {} failed: {}",
            args.join(OsStr::new(" ")).to_string_lossy(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    return Ok(String::from_utf8(output.stdout)?);
}

pub(crate) struct Repository {
    common_dir: PathBuf,
    prefix: PathBuf,
    head: String,
}

impl Repository {
    pub(crate) fn locate(root: &Path) -> Result<Option<Self>> {
        let located = Command::new("git")
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
                "--show-prefix",
                "--git-path",
                "HEAD",
            ])
            .current_dir(root)
            .output()?;

        if located.status.code() == Some(128) {
            return Ok(None);
        }

        if !located.status.success() {
            return Err(failure(format!(
                "cannot locate the Git repository: {}",
                String::from_utf8_lossy(&located.stderr).trim()
            )));
        }

        let located = String::from_utf8(located.stdout)?;
        let mut lines = located.lines();
        let common_dir = PathBuf::from(
            lines
                .next()
                .ok_or_else(|| return failure("missing Git common directory"))?,
        );
        let prefix = PathBuf::from(lines.next().unwrap_or_default());
        let head_path = lines
            .next()
            .ok_or_else(|| return failure("missing Git HEAD path"))?;
        let stored_head = fs::read_to_string(head_path)?;
        let head = if stored_head.trim_end() == "ref: refs/heads/.invalid" {
            // Reftable repositories keep the actual HEAD in the table, not in this file.
            let symbolic = Command::new("git")
                .args(["symbolic-ref", "--quiet", "HEAD"])
                .current_dir(root)
                .output()?;

            if symbolic.status.success() {
                format!("ref: {}", str::from_utf8(&symbolic.stdout)?.trim_end())
            } else {
                git(&[
                    "-C".as_ref(),
                    root.as_os_str(),
                    "rev-parse".as_ref(),
                    "--verify".as_ref(),
                    "HEAD^{commit}".as_ref(),
                ])?
                .trim_end()
                .to_owned()
            }
        } else {
            stored_head.trim_end().to_owned()
        };

        return Ok(Some(Self {
            common_dir,
            prefix,
            head,
        }));
    }

    pub(crate) fn prefix(&self) -> &Path {
        return &self.prefix;
    }

    // Build scripts may run any Git command in the replica. A shared clone reads
    // the original objects, but its refs, index, config, and hooks are private.
    pub(crate) fn clone_for(&self, checkout: &Path, git_dir: &Path) -> Result<()> {
        let mut hooks = OsString::from("core.hooksPath=");
        hooks.push(git_dir.join("hooks"));
        git(&[
            "clone".as_ref(),
            "--bare".as_ref(),
            "--shared".as_ref(),
            "--quiet".as_ref(),
            "--config".as_ref(),
            hooks.as_os_str(),
            "--".as_ref(),
            self.common_dir.as_os_str(),
            git_dir.as_os_str(),
        ])?;

        let private = |args: &[&OsStr]| -> Result<String> {
            return git(&[&["--git-dir".as_ref(), git_dir.as_os_str()], args].concat());
        };
        private(&["remote".as_ref(), "remove".as_ref(), "origin".as_ref()])?;
        private(&["config".as_ref(), "core.bare".as_ref(), "false".as_ref()])?;

        if fs::read_to_string(git_dir.join("HEAD"))?.trim_end() != self.head {
            if let Some(branch) = self.head.strip_prefix("ref: ") {
                private(&["symbolic-ref".as_ref(), "HEAD".as_ref(), branch.as_ref()])?;
            } else {
                private(&[
                    "update-ref".as_ref(),
                    "--no-deref".as_ref(),
                    "HEAD".as_ref(),
                    self.head.as_ref(),
                ])?;
            }
        }

        let mut link = OsString::from("gitdir: ");
        link.push(git_dir);
        link.push("\n");
        fs::write(checkout.join(".git"), link.as_encoded_bytes())?;
        return Ok(());
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FileState {
    pub(crate) digest: String,
    pub(crate) mode: u32,
    pub(crate) size: u64,
    pub(crate) link: Option<PathBuf>,
}

pub(crate) type Snapshot = BTreeMap<String, FileState>;

pub(crate) fn digest(bytes: &[u8]) -> String {
    return format!("{:x}", Sha256::digest(bytes));
}

pub(crate) fn canonical(path: &Path) -> Result<PathBuf> {
    let resolved = fs::canonicalize(path)
        .map_err(|error| return failure(format!("cannot resolve {}: {error}", path.display())))?;
    #[cfg(windows)]
    {
        let path_str = resolved.to_str().unwrap_or("");
        if let Some(stripped) = path_str.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{stripped}")));
        } else if let Some(stripped) = path_str.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(stripped));
        }
    }
    return Ok(resolved);
}

#[cfg(unix)]
fn file_mode(info: &fs::Metadata) -> u32 {
    return info.permissions().mode() & 0o7777;
}

#[cfg(windows)]
fn file_mode(_info: &fs::Metadata) -> u32 {
    return 0o644;
}

pub(crate) fn relative_path(root: &Path, name: &Path) -> Result<(PathBuf, String)> {
    let path = canonical(&root.join(name))?;
    let relative = path.strip_prefix(root).map_err(|error| {
        return failure_with_source(
            format!(
                "source path is outside the supported workspace: {}",
                path.display()
            ),
            error,
        );
    })?;
    let relative = relative
        .to_str()
        .ok_or_else(|| return failure("workspace path is not UTF-8"))?
        .replace('\\', "/");

    return Ok((path, relative));
}

pub(crate) fn safe_relative(name: &str) -> Result<PathBuf> {
    let path: PathBuf = Path::new(name)
        .components()
        .filter(|part| return !matches!(part, Component::CurDir))
        .collect();

    if name.is_empty()
        || path.components().next().is_none()
        || path
            .components()
            .any(|part| return !matches!(part, Component::Normal(_)))
    {
        return Err(failure(format!("unsafe relative path: {name:?}")));
    }
    return Ok(path);
}

pub(crate) fn assert_no_symlink(root: &Path, path: &Path) -> Result<()> {
    let relative = path.strip_prefix(root).map_err(|error| {
        return failure_with_source(format!("path escaped workspace: {}", path.display()), error);
    })?;

    let mut current = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(failure(format!(
                "path escaped workspace: {}",
                path.display()
            )));
        }

        current.push(component);

        match fs::symlink_metadata(&current) {
            Ok(info) if info.file_type().is_symlink() => {
                return Err(failure(format!(
                    "symlinks are not supported in verified workspaces: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    return Ok(());
}

#[cfg(unix)]
fn open_regular(path: &Path) -> Result<File> {
    let descriptor = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;

    let file = File::from(descriptor);
    if !file.metadata()?.is_file() {
        return Err(failure(format!(
            "non-regular workspace file is not supported: {}",
            path.display()
        )));
    }
    return Ok(file);
}

#[cfg(windows)]
fn open_regular(path: &Path) -> Result<File> {
    let info = fs::symlink_metadata(path)?;
    if info.file_type().is_symlink() {
        return Err(failure(format!(
            "symlinks are not supported in verified workspaces: {}",
            path.display()
        )));
    }
    if !info.is_file() {
        return Err(failure(format!(
            "non-regular workspace file is not supported: {}",
            path.display()
        )));
    }
    return Ok(File::open(path)?);
}

pub(crate) fn read_regular(path: &Path) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    open_regular(path)?.read_to_end(&mut data)?;
    return Ok(data);
}

fn file_link(
    root: &Path,
    path: &Path,
    exclusions: &[PathBuf],
    gitignores: &GitIgnoreStack,
) -> Result<PathBuf> {
    let original = fs::read_link(path)?;
    let mut link = original.clone();
    let mut current = path.to_path_buf();

    for _ in 0..40 {
        let parent = current
            .parent()
            .ok_or_else(|| return failure("symlink has no parent"))?;

        let mut relative = parent.strip_prefix(root)?.to_path_buf();
        for component in link.components() {
            match component {
                Component::Normal(name) => relative.push(name),
                Component::CurDir => {}
                Component::ParentDir if relative.pop() => {}
                _ => {
                    return Err(failure(format!(
                        "symlink escapes workspace: {}",
                        path.display()
                    )));
                }
            }
        }

        if relative.components().any(|component| {
            return IGNORED_DIRS
                .iter()
                .any(|name| return component.as_os_str() == *name);
        }) || exclusions
            .iter()
            .any(|excluded| return relative.starts_with(excluded))
            || gitignores.is_path_or_parent_ignored(root, &relative)?
        {
            return Err(failure(format!(
                "symlink targets excluded path: {}",
                path.display()
            )));
        }

        current = root.join(&relative);
        let parent = current
            .parent()
            .ok_or_else(|| return failure("symlink target has no parent"))?;

        assert_no_symlink(root, parent)?;

        match fs::symlink_metadata(&current) {
            Ok(info) if info.is_file() => return Ok(original),
            Ok(info) if info.file_type().is_symlink() => link = fs::read_link(&current)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(original),
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(failure(format!(
                    "symlink target is not a regular file: {}",
                    path.display()
                )));
            }
        }
    }

    return Err(failure(format!(
        "symlink chain is cyclic or too deep: {}",
        path.display()
    )));
}

struct ScanFile {
    path: PathBuf,
    name: String,
    state: FileState,
}

enum ScanVisit {
    Directory(PathBuf),
    Leave(usize),
}

fn file_chunks<T, F>(files: &mut [T], process: F) -> Result<()>
where
    T: Send,
    F: Fn(&mut [T]) -> Result<()> + Sync,
{
    let workers = if files.len() >= 16 {
        thread::available_parallelism().map_or(1, |count| return count.get().min(4))
    } else {
        1
    };

    if workers == 1 {
        return process(files);
    }

    let chunk_size = files.len().div_ceil(workers);
    return thread::scope(|scope| {
        let tasks: Vec<_> = files
            .chunks_mut(chunk_size)
            .map(|chunk| return scope.spawn(|| return process(chunk)))
            .collect();

        let outcomes: Vec<_> = tasks
            .into_iter()
            .map(|task| {
                return task
                    .join()
                    .map_err(|payload| {
                        let message = payload
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| return payload.downcast_ref::<&str>().copied())
                            .unwrap_or("unknown panic payload");
                        return failure(format!("workspace file worker panicked: {message}"));
                    })
                    .and_then(|outcome| return outcome);
            })
            .collect();
        return outcomes.into_iter().collect();
    });
}

fn stream_regular(
    path: &Path,
    expected_size: u64,
    buffer: &mut [u8],
    mut destination: impl Write,
) -> Result<String> {
    let mut file = open_regular(path)?;
    let mut hash = Sha256::new();
    let mut total = 0;

    loop {
        let read = match file.read(buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        total += read as u64;
        if total > expected_size {
            break;
        }

        let bytes = buffer
            .get(..read)
            .ok_or_else(|| return failure("invalid workspace file read length"))?;
        hash.update(bytes);
        destination.write_all(bytes)?;
    }

    if total != expected_size {
        return Err(failure(format!(
            "file changed during snapshot: {}",
            path.display()
        )));
    }
    return Ok(format!("{:x}", hash.finalize()));
}

pub(crate) fn scan(
    root: &Path,
    limit: u64,
    exclusions: &[PathBuf],
    sources: &GitIgnoreStack,
    validate_manifests: bool,
) -> Result<Snapshot> {
    let mut files = Vec::new();
    let mut total = 0_u64;
    let mut gitignores = sources.clone();

    let mut pending = vec![ScanVisit::Directory(root.to_path_buf())];
    while let Some(visit) = pending.pop() {
        let directory = match visit {
            ScanVisit::Directory(directory) => directory,
            ScanVisit::Leave(depth) => {
                gitignores.ignores.truncate(depth);
                continue;
            }
        };
        pending.push(ScanVisit::Leave(gitignores.ignores.len()));
        gitignores.push_dir(root, &directory);

        let mut entries = fs::read_dir(&directory)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);

        for entry in entries {
            let name = entry.file_name();
            if IGNORED_DIRS.iter().any(|ignored| return name == *ignored) {
                continue;
            }

            let path = entry.path();
            let relative = path.strip_prefix(root)?;
            if exclusions
                .iter()
                .any(|excluded| return relative.starts_with(excluded))
            {
                continue;
            }

            let info = fs::symlink_metadata(&path)?;
            let is_dir = info.is_dir();

            if gitignores.is_ignored(relative, is_dir) {
                continue;
            }

            if is_dir {
                pending.push(ScanVisit::Directory(path));
                continue;
            }

            let link = if info.file_type().is_symlink() {
                if validate_manifests && name == "Cargo.toml" {
                    return Err(failure(format!(
                        "Cargo manifest cannot be a symlink: {}",
                        path.display()
                    )));
                }

                Some(file_link(root, &path, exclusions, sources)?)
            } else {
                None
            };

            if name
                .as_encoded_bytes()
                .starts_with(b".statement-spacing-tmp-")
            {
                continue;
            }

            if !info.is_file() && link.is_none() {
                return Err(failure(format!(
                    "non-regular workspace file is not supported: {}",
                    path.display()
                )));
            }

            total = total
                .checked_add(info.len())
                .filter(|size| return *size <= limit)
                .ok_or_else(|| {
                    return failure(
                        "workspace snapshot exceeds --max-snapshot-mib; nothing was changed",
                    );
                })?;

            let name = relative
                .to_str()
                .ok_or_else(|| return failure("workspace path is not UTF-8"))?
                .replace('\\', "/");

            let (digest, size) = link.as_ref().map_or_else(
                || return (String::new(), info.len()),
                |target| {
                    let bytes = target.as_os_str().as_encoded_bytes();
                    return (digest(bytes), bytes.len() as u64);
                },
            );
            files.push(ScanFile {
                path,
                name,
                state: FileState {
                    digest,
                    mode: file_mode(&info),
                    size,
                    link,
                },
            });
        }
    }

    file_chunks(&mut files, |chunk| {
        let mut buffer = vec![0; 64 * 1024];
        for file in chunk {
            if file.state.link.is_some() {
                continue;
            }

            file.state.digest = if validate_manifests
                && file.path.file_name() == Some("Cargo.toml".as_ref())
            {
                let mut bytes = Vec::new();
                let hash = stream_regular(&file.path, file.state.size, &mut buffer, &mut bytes)?;
                validate_manifest(&file.path, &bytes)?;
                hash
            } else {
                stream_regular(&file.path, file.state.size, &mut buffer, io::sink())?
            };
        }

        return Ok(());
    })?;

    return Ok(files
        .into_iter()
        .map(|file| return (file.name, file.state))
        .collect());
}

pub(crate) fn assert_snapshot(
    root: &Path,
    expected: &Snapshot,
    limit: u64,
    exclusions: &[PathBuf],
    sources: &GitIgnoreStack,
) -> Result<()> {
    let actual = scan(root, limit, exclusions, sources, false)?;

    if actual == *expected {
        return Ok(());
    }

    let actual_names: BTreeSet<_> = actual.keys().collect();
    let expected_names: BTreeSet<_> = expected.keys().collect();
    let changed = actual_names
        .symmetric_difference(&expected_names)
        .copied()
        .chain(
            actual_names
                .intersection(&expected_names)
                .copied()
                .filter(|name| return actual.get(*name) != expected.get(*name)),
        )
        .take(10)
        .map(String::as_str)
        .collect::<Vec<_>>();

    return Err(failure(format!(
        "workspace changed during validation: {}",
        changed.join(", ")
    )));
}

fn verify_copy_parent(root: &Path, parent: &Path, verified: &mut HashSet<PathBuf>) -> Result<()> {
    let unverified: Vec<_> = parent
        .ancestors()
        .take_while(|directory| return !verified.contains(*directory))
        .collect();
    for directory in unverified.into_iter().rev() {
        let info = fs::symlink_metadata(root.join(directory))?;
        if !info.is_dir() {
            return Err(failure(format!(
                "workspace directory changed while copying: {}",
                directory.display()
            )));
        }

        verified.insert(directory.to_path_buf());
    }
    return Ok(());
}

pub(crate) fn copy_snapshot(
    root: &Path,
    replica: &Path,
    files: &Snapshot,
    exclusions: &[PathBuf],
    sources: &GitIgnoreStack,
) -> Result<()> {
    if replica.try_exists()? {
        return Err(failure(format!(
            "replica already exists: {}",
            replica.display()
        )));
    }

    fs::create_dir_all(replica)?;

    let mut verified = HashSet::from([PathBuf::new()]);
    let mut created = HashSet::from([PathBuf::new()]);
    let mut regular = Vec::new();

    for (name, state) in files {
        let relative = safe_relative(name)?;
        let parent = relative
            .parent()
            .ok_or_else(|| return failure("replica file has no parent"))?;
        verify_copy_parent(root, parent, &mut verified)?;
        if created.insert(parent.to_path_buf()) {
            fs::create_dir_all(replica.join(parent))?;
        }

        if let Some(link) = &state.link {
            if file_link(root, &root.join(&relative), exclusions, sources)? != *link {
                return Err(failure(format!("source changed while copying: {name}")));
            }

            let destination = replica.join(&relative);
            #[cfg(unix)]
            symlink(link, destination)?;
            #[cfg(windows)]
            symlink_file(link, destination)?;
        } else {
            regular.push((relative, state));
        }
    }

    return file_chunks(&mut regular, |chunk| {
        let mut buffer = vec![0; 64 * 1024];
        for (relative, state) in chunk {
            let destination = replica.join(&*relative);
            let output = File::create_new(&destination)?;
            let hash = stream_regular(&root.join(&*relative), state.size, &mut buffer, &output)?;
            if hash != state.digest {
                return Err(failure(format!(
                    "source changed while copying: {}",
                    relative.display()
                )));
            }

            #[cfg(unix)]
            output.set_permissions(fs::Permissions::from_mode(state.mode))?;
        }

        return Ok(());
    });
}

const INHERITED_CONFIG: [&str; 4] = [
    "rustfmt.toml",
    ".rustfmt.toml",
    ".cargo/config",
    ".cargo/config.toml",
];

/// The directory Cargo reads its user-level configuration from.
pub(crate) fn cargo_home() -> Option<PathBuf> {
    return env::var_os("CARGO_HOME")
        .filter(|path| return !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            #[cfg(windows)]
            let home = env::var_os("USERPROFILE");
            #[cfg(not(windows))]
            let home = env::var_os("HOME");
            return home.map(|home| return PathBuf::from(home).join(".cargo"));
        });
}

/// Finds configuration in `directory` or an ancestor that Cargo or rustfmt
/// run below it would inherit, and with `git`, a repository Git would find.
pub(crate) fn inherited_config(directory: &Path, git: bool) -> Option<PathBuf> {
    // Cargo reads $CARGO_HOME/config.toml for every workspace, so the verified copy inherits it too.
    let cargo_home = cargo_home().and_then(|path| return fs::canonicalize(path).ok());
    let git = git.then_some(".git");

    for parent in directory.ancestors() {
        for name in INHERITED_CONFIG.into_iter().chain(git) {
            let candidate = parent.join(name);
            let in_cargo_home = name.starts_with(".cargo/")
                && cargo_home.is_some()
                && fs::canonicalize(parent.join(".cargo")).ok() == cargo_home;

            if fs::symlink_metadata(&candidate).is_ok() && !in_cargo_home {
                return Some(candidate);
            }
        }
    }

    return None;
}

pub(crate) fn reject_ancestor_config(root: &Path) -> Result<()> {
    if let Some(candidate) = root
        .parent()
        .and_then(|parent| return inherited_config(parent, false))
    {
        return Err(failure(format!(
            "inherited configuration outside workspace is not relocatable: {}. Put this configuration in the workspace before using verified mode.",
            candidate.display()
        )));
    }

    if let Some(rustfmt) = env::var_os("RUSTFMT")
        && !rustfmt.is_empty()
        && !Path::new(&rustfmt).is_absolute()
    {
        return Err(failure("RUSTFMT must be an absolute path in verified mode"));
    }
    return Ok(());
}

pub(crate) struct PackageScopes {
    names: BTreeMap<PathBuf, String>,
}

impl PackageScopes {
    pub(crate) fn len(&self) -> usize {
        return self.names.len();
    }

    pub(crate) fn owner(&self, path: &Path) -> Option<&str> {
        return path
            .ancestors()
            .skip(1)
            .find_map(|dir| return self.names.get(dir).map(String::as_str));
    }

    pub(crate) fn covers_compiler_inputs(
        &self,
        root: &Path,
        artifacts: &[Value],
        run_id: &str,
    ) -> Option<()> {
        let mut compiled = BTreeSet::new();
        for artifact in artifacts {
            let manifest = Path::new(artifact.get("manifest_path")?.as_str()?);
            let owner = self.owner(manifest.strip_prefix(root).ok()?)?;
            let dep_info = compiler_dep_info(artifact, run_id)?;
            let (_, inputs) = dep_info.lines().next()?.split_once(": ")?;

            // Escaped or continued Makefile paths are not safe to split on spaces.
            if inputs.contains(['\\', '\t', '$', '#']) {
                return None;
            }

            for input in inputs.split_ascii_whitespace() {
                let path = canonical(&root.join(input)).ok()?;

                if let Ok(relative) = path.strip_prefix(root)
                    && self.owner(relative) != Some(owner)
                {
                    return None;
                }
            }

            compiled.insert(owner);
        }
        return (compiled.len() == self.len()).then_some(());
    }
}

fn compiler_dep_info(artifact: &Value, run_id: &str) -> Option<String> {
    if artifact.get("fresh")?.as_bool()? {
        return None;
    }

    let [metadata] = artifact.get("filenames")?.as_array()?.as_slice() else {
        return None;
    };
    let metadata = Path::new(metadata.as_str()?);

    if !metadata.is_absolute() || metadata.extension()? != "rmeta" {
        return None;
    }

    let stem = metadata.file_stem()?.to_str()?.strip_prefix("lib")?;
    let path = metadata.with_file_name(format!("{stem}.d"));
    let mut contents = String::new();
    open_regular(&path)
        .ok()?
        .take(MAX_JSON_BYTES + 1)
        .read_to_string(&mut contents)
        .ok()?;
    let contains_nonce = contents.lines().any(|line| {
        return line.strip_prefix("# env-dep:STATEMENT_SPACING_RUN_ID=") == Some(run_id);
    });
    return (contents.len() as u64 <= MAX_JSON_BYTES && contains_nonce).then_some(contents);
}

pub(crate) fn validate_metadata(root: &Path, metadata: &Value) -> Result<Option<PackageScopes>> {
    let text = |value: &Value| {
        return value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| return failure("malformed Cargo metadata"));
    };

    let root = canonical(root)?;

    if canonical(Path::new(&text(&metadata["workspace_root"])?))? != root {
        return Err(failure(
            "Cargo resolved a different workspace in the verification replica",
        ));
    }

    let members = metadata["workspace_members"]
        .as_array()
        .ok_or_else(|| return failure("malformed Cargo metadata"))?;
    let packages = metadata["packages"]
        .as_array()
        .ok_or_else(|| return failure("malformed Cargo metadata"))?;

    let mut found = false;
    let mut separate = members.len() > 1 && packages.len() == members.len();
    let mut scopes = PackageScopes {
        names: BTreeMap::new(),
    };

    let mut targets = Vec::new();

    for package in packages
        .iter()
        .filter(|package| return members.contains(&package["id"]))
    {
        found = true;

        let (manifest, _) = relative_path(&root, Path::new(&text(&package["manifest_path"])?))?;
        let parent = manifest
            .parent()
            .ok_or_else(|| return failure("Cargo manifest has no parent"))?;
        let dir = parent.strip_prefix(&root)?;
        let name = package["name"]
            .as_str()
            .filter(|name| return !name.is_empty());
        if let Some(name) = name {
            separate &= scopes
                .names
                .insert(dir.to_path_buf(), name.to_owned())
                .is_none();
        } else {
            separate = false;
        }

        for target in package["targets"]
            .as_array()
            .ok_or_else(|| return failure("malformed Cargo metadata"))?
        {
            let (path, _) = relative_path(&root, Path::new(&text(&target["src_path"])?))?;
            separate &= path.starts_with(parent);
            // Build scripts and proc macros can observe sources outside their package.
            if target["kind"].as_array().is_some_and(|kinds| {
                return kinds.iter().any(|kind| {
                    return matches!(kind.as_str(), Some("custom-build" | "proc-macro"));
                });
            }) {
                separate = false;
            }

            targets.push((name, path.strip_prefix(&root)?.to_path_buf()));
        }

        let dependencies = package["dependencies"]
            .as_array()
            .ok_or_else(|| return failure("malformed Cargo metadata"))?;
        // Metadata without the dependency graph cannot rule out feature unification across members.
        separate &= dependencies.is_empty();

        for dependency in dependencies {
            if let Some(path) = dependency["path"]
                .as_str()
                .filter(|path| return !path.is_empty())
            {
                relative_path(&root, Path::new(path))?;
            }
        }
    }

    if !found {
        return Err(failure("the workspace has no compilable member packages"));
    }

    let unique_names = scopes.names.values().collect::<BTreeSet<_>>().len() == scopes.len();

    return Ok((separate
        && unique_names
        && targets.iter().all(|(name, path)| {
            return scopes.owner(path) == *name;
        }))
    .then_some(scopes));
}

fn validate_manifest_value(path: &Path, value: &toml::Value) -> Result<()> {
    match value {
        toml::Value::Table(table) => {
            for (key, child) in table {
                if matches!(key.as_str(), "path" | "build")
                    && let Some(name) = child.as_str().filter(|name| {
                        let path = Path::new(name);

                        return path.is_absolute() || path.has_root();
                    })
                {
                    return Err(failure(format!(
                        "absolute manifest path cannot be relocated safely: {}: {name}",
                        path.display()
                    )));
                }

                validate_manifest_value(path, child)?;
            }
        }
        toml::Value::Array(values) => {
            for child in values {
                validate_manifest_value(path, child)?;
            }
        }
        _ => {}
    }

    return Ok(());
}

fn validate_manifest(path: &Path, bytes: &[u8]) -> Result<()> {
    let document = str::from_utf8(bytes).map_err(|error| {
        return failure(format!(
            "invalid Cargo manifest {}: {error}",
            path.display()
        ));
    })?;
    let value = toml::from_str(document).map_err(|error| {
        return failure(format!(
            "invalid Cargo manifest {}: {error}",
            path.display()
        ));
    })?;
    return validate_manifest_value(path, &value);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::StripPrefixError;

    #[test]
    fn outside_workspace_errors_retain_prefix_sources() {
        let temporary = tempfile::tempdir().expect("create workspace fixture");
        let root = temporary.path().join("workspace");
        let outside = temporary.path().join("outside.rs");

        fs::create_dir_all(&root).expect("create workspace directory");

        fs::write(&outside, "fn main() {}\n").expect("write outside source");

        let root = canonical(&root).expect("canonical workspace root");
        let outside = canonical(&outside).expect("canonical outside path");

        for (error, message) in [
            (
                relative_path(&root, &outside).expect_err("outside source must be rejected"),
                format!(
                    "source path is outside the supported workspace: {}",
                    outside.display()
                ),
            ),
            (
                assert_no_symlink(&root, &outside).expect_err("escaped path must be rejected"),
                format!("path escaped workspace: {}", outside.display()),
            ),
        ] {
            assert_eq!(error.to_string(), message);
            assert!(matches!(
                error.source(),
                Some(source) if source.is::<StripPrefixError>()
            ));
        }
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn snapshot_preserves_file_links_and_detects_retargeting() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("source");
        let replica = temporary.path().join("replica");

        fs::create_dir_all(root.join("vendor"))?;
        fs::write(root.join("vendor/AGENTS.md"), "instructions")?;
        fs::write(root.join("vendor/OTHER.md"), "instructions")?;
        symlink("AGENTS.md", root.join("vendor/CLAUDE.md"))?;
        symlink("CLAUDE.md", root.join("vendor/CHAIN.md"))?;
        symlink("missing", root.join("vendor/DANGLING.md"))?;

        let sources = GitIgnoreStack::default();
        let original = scan(&root, 1024, &[], &sources, false)?;
        copy_snapshot(&root, &replica, &original, &[], &sources)?;
        assert_snapshot(&replica, &original, 1024, &[], &sources)?;
        assert_eq!(
            fs::read_link(replica.join("vendor/CLAUDE.md"))?,
            Path::new("AGENTS.md")
        );
        assert_eq!(
            fs::read_to_string(replica.join("vendor/CHAIN.md"))?,
            "instructions"
        );

        fs::write(replica.join("vendor/AGENTS.md"), "replica only")?;
        assert_eq!(
            fs::read_to_string(replica.join("vendor/CLAUDE.md"))?,
            "replica only"
        );
        assert_eq!(
            fs::read_to_string(root.join("vendor/CLAUDE.md"))?,
            "instructions"
        );

        fs::remove_file(root.join("vendor/CLAUDE.md"))?;
        symlink("OTHER.md", root.join("vendor/CLAUDE.md"))?;
        assert!(assert_snapshot(&root, &original, 1024, &[], &sources).is_err());
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn snapshot_rejects_unsafe_file_links() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("source");
        fs::create_dir_all(root.join("target"))?;

        fs::write(temporary.path().join("external"), "outside")?;
        fs::write(root.join("target/generated"), "excluded")?;
        fs::write(root.join("regular"), "inside")?;
        for target in ["../external", "target/generated", "link", "target"] {
            let link = root.join("link");
            symlink(target, &link)?;

            assert!(
                scan(&root, 1024, &[], &GitIgnoreStack::default(), false).is_err(),
                "accepted {target}"
            );

            fs::remove_file(link)?;
        }

        symlink("../external", root.join("indirect"))?;
        symlink("indirect", root.join("link"))?;

        let gitignores = GitIgnoreStack::default();
        assert!(file_link(&root, &root.join("link"), &[], &gitignores).is_err());
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn snapshot_exclusions_preserve_siblings_and_reject_link_bypasses() -> Result<()> {
        use rustix::fs::{CWD, mkfifoat};

        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("source");
        let replica = temporary.path().join("replica");

        fs::create_dir_all(root.join("results"))?;
        fs::create_dir_all(root.join("results-kept"))?;
        mkfifoat(CWD, root.join("results/live.fifo"), Mode::RUSR | Mode::WUSR)?;
        fs::write(root.join("results-kept/source.rs"), "fn main() {}")?;

        let exclusions = vec![safe_relative("results")?];

        let sources = GitIgnoreStack::default();
        assert!(scan(&root, 1024, &[], &sources, false).is_err());

        let original = scan(&root, 1024, &exclusions, &sources, false)?;
        copy_snapshot(&root, &replica, &original, &exclusions, &sources)?;
        assert_eq!(
            fs::read_to_string(replica.join("results-kept/source.rs"))?,
            "fn main() {}"
        );
        assert!(!replica.join("results").exists());

        fs::write(root.join("results/new-output"), "not tracked")?;
        assert_snapshot(&root, &original, 1024, &exclusions, &sources)?;
        symlink("results/new-output", root.join("bypass"))?;
        assert!(scan(&root, 1024, &exclusions, &sources, false).is_err());
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn snapshot_honors_gitignore_and_ignores_fifos_and_build_artifacts() -> Result<()> {
        use rustix::fs::{CWD, mkfifoat};

        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("source");
        let replica = temporary.path().join("replica");

        fs::create_dir_all(root.join("benchmarks/results"))?;
        fs::create_dir_all(root.join("packages/typescript/node_modules"))?;
        fs::create_dir_all(root.join("src"))?;
        fs::write(
            root.join(".gitignore"),
            "/benchmarks/results/\nnode_modules/\n*.ignored\n.env.*\n!.env.example\n",
        )?;

        mkfifoat(
            CWD,
            root.join("benchmarks/results/large-live.fifo"),
            Mode::RUSR | Mode::WUSR,
        )?;

        fs::write(
            root.join("packages/typescript/node_modules/package.json"),
            "{}",
        )?;
        fs::write(root.join("src/lib.rs"), "pub fn run() {}")?;
        fs::write(root.join("file.ignored"), "not tracked")?;
        fs::write(root.join(".env.example"), "PUBLIC_KEY=123")?;
        fs::write(root.join(".env.secret"), "SECRET_KEY=456")?;

        let sources = GitIgnoreStack::default();
        let original = scan(&root, 1024 * 1024, &[], &sources, false)?;
        assert!(original.contains_key(".gitignore"));
        assert!(original.contains_key("src/lib.rs"));
        assert!(original.contains_key(".env.example"));
        assert!(!original.contains_key(".env.secret"));
        assert!(!original.contains_key("file.ignored"));
        assert!(!original.contains_key("packages/typescript/node_modules/package.json"));
        assert!(!original.contains_key("benchmarks/results/large-live.fifo"));

        copy_snapshot(&root, &replica, &original, &[], &sources)?;

        assert_eq!(
            fs::read_to_string(replica.join("src/lib.rs"))?,
            "pub fn run() {}"
        );
        assert!(!replica.join("benchmarks").exists());
        assert!(!replica.join("packages/typescript/node_modules").exists());
        assert!(!replica.join(".env.secret").exists());
        assert_eq!(
            fs::read_to_string(replica.join(".env.example"))?,
            "PUBLIC_KEY=123"
        );
        return Ok(());
    }
}
