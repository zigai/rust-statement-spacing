use crate::transaction::atomic_json;
use crate::workspace::{self, FileState, GitIgnoreStack, Repository, Snapshot};
use crate::{Result, failure};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
#[cfg(windows)]
use std::os::windows::fs::symlink_file;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA: u64 = 1;
const MANIFEST_SCHEMA: u64 = 2;
const STALE_AFTER_SECS: u64 = 30 * 86_400;
const OWNER_FILE: &str = "owner.json";
const MANIFEST_FILE: &str = "manifest.json";
const LOCK_FILE: &str = ".lock";
const CHECKOUT_DIR: &str = "workspace";

pub(crate) struct ReplicaWorkspace {
    /// Canonical path to the workspace directory inside the replica checkout.
    pub(crate) path: PathBuf,
    /// True when backed by a persistent cache directory under
    /// `~/.cache/statement-spacing/replicas/<hash>`.
    pub(crate) persistent: bool,
    base: Option<PathBuf>,
    prefix: PathBuf,
    // Held for the replica's lifetime so no other run syncs or prunes it.
    _lock: Option<File>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    digest: String,
    mode: u32,
    size: u64,
    link: Option<String>,
    mtime: (i64, u32),
    // Every write, truncate, chmod, or timestamp change moves ctime, and an
    // atomic replace changes the inode, so these expose edits that restore mtime.
    inode: (u64, u64),
    ctime: (i64, i64),
}

type Manifest = BTreeMap<String, Entry>;

struct Owner {
    root: String,
    prefix: String,
    last_used: u64,
}

/// Prepares a verification replica matching `original`.
///
/// When `allow_persistent` is true and `root` is not inside `std::env::temp_dir()`,
/// uses a deterministic workspace-locked directory under
/// `~/.cache/statement-spacing/replicas/<hash>/` and incrementally syncs only
/// changed, added, and removed files, preserving mtimes of untouched files.
/// Otherwise copies into `temporary/workspace`.
///
/// Always creates a fresh per-run private git directory under `temporary/git` when
/// `root` is inside a Git repository, so build-script git mutations never leak
/// across runs.
///
/// # Errors
///
/// Fails when the source changes while copying, a workspace path contains a
/// symlinked directory, Git cannot create the private clone, or the replica
/// cannot be written.
pub(crate) fn prepare(
    root: &Path,
    temporary: &Path,
    original: &Snapshot,
    exclusions: &[PathBuf],
    gitignores: &GitIgnoreStack,
    allow_persistent: bool,
) -> Result<ReplicaWorkspace> {
    let replicas = if allow_persistent && !is_ephemeral_root(root) {
        replicas_root()
    } else {
        None
    };

    return prepare_in(
        root,
        temporary,
        original,
        exclusions,
        gitignores,
        replicas.as_deref(),
    );
}

/// Updates the persistent replica's on-disk manifest after files in the replica
/// were modified, so the next run can skip rewriting already-matching files.
/// No-op when `!replica.persistent`.
///
/// # Errors
///
/// Fails when a replica file cannot be inspected or the manifest cannot be written.
pub(crate) fn save_manifest(replica: &ReplicaWorkspace, snapshot: &Snapshot) -> Result<()> {
    let Some(base) = replica.base.as_ref().filter(|_| return replica.persistent) else {
        return Ok(());
    };
    let manifest_path = base.join(MANIFEST_FILE);
    let previous = read_manifest(&manifest_path).unwrap_or_default();
    let mut entries = Manifest::new();

    for (name, state) in snapshot {
        let path = replica.path.join(workspace::safe_relative(name)?);
        let info = match fs::symlink_metadata(&path) {
            Ok(info) => info,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };

        let known = previous
            .get(name)
            .filter(|entry| return unchanged(&path, &info, state, Some(entry)));
        if let Some(entry) = known {
            entries.insert(name.clone(), entry.clone());
        } else if let Some(entry) = observe(&path, &info, state)? {
            entries.insert(name.clone(), entry);
        }
    }

    atomic_json(&manifest_path, &manifest_json(&entries))?;

    if let Some(owner) = read_owner(&base.join(OWNER_FILE)) {
        write_owner(
            base,
            &Owner {
                root: owner.root,
                prefix: replica.prefix.to_string_lossy().into_owned(),
                last_used: now_unix(),
            },
        )?;
    }

    return Ok(());
}

/// Best-effort cleanup of stale persistent replicas whose recorded workspace root
/// no longer exists or has not been used for 30 days. Never fails the caller.
pub(crate) fn prune_stale_replicas() {
    if let Some(replicas) = replicas_root() {
        prune_in(&replicas, now_unix());
    }
}

fn prepare_in(
    root: &Path,
    temporary: &Path,
    original: &Snapshot,
    exclusions: &[PathBuf],
    gitignores: &GitIgnoreStack,
    replicas: Option<&Path>,
) -> Result<ReplicaWorkspace> {
    let repository = Repository::locate(root)?;
    let prefix = repository
        .as_ref()
        .map(|repository| return repository.prefix().to_path_buf())
        .unwrap_or_default();

    let identity = replicas.and_then(|replicas| return persistent_base(replicas, root, &prefix));
    let (identity, lock) = identity.map_or((None, None), |(base, owner, lock)| {
        return (Some((base, owner)), Some(lock));
    });

    let checkout = match &identity {
        Some((base, owner)) => {
            sync_persistent(root, base, owner, &prefix, original, exclusions, gitignores)?
        }
        None => {
            let checkout = temporary.join(CHECKOUT_DIR);
            workspace::copy_snapshot(
                root,
                &checkout.join(&prefix),
                original,
                exclusions,
                gitignores,
            )?;
            checkout
        }
    };

    remove_path(&checkout.join(".git"))?;

    if let Some(repository) = &repository {
        repository.clone_for(&checkout, &temporary.join("git"))?;
    }

    let path = workspace::canonical(&checkout.join(&prefix))?;

    if let Some((base, owner)) = &identity {
        write_owner(base, owner)?;
    }

    return Ok(ReplicaWorkspace {
        path,
        persistent: identity.is_some(),
        base: identity.map(|(base, _)| return base),
        prefix,
        _lock: lock,
    });
}

#[cfg(unix)]
fn cache_home() -> Option<PathBuf> {
    let absolute = |name: &str| {
        return env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| return path.is_absolute());
    };
    return absolute("XDG_CACHE_HOME")
        .or_else(|| return absolute("HOME").map(|home| return home.join(".cache")));
}

#[cfg(windows)]
fn cache_home() -> Option<PathBuf> {
    let present = |name: &str| {
        return env::var_os(name)
            .filter(|path| return !path.is_empty())
            .map(PathBuf::from);
    };

    return present("LOCALAPPDATA").or_else(|| {
        return present("USERPROFILE").map(|profile| return profile.join("AppData").join("Local"));
    });
}

fn replicas_root() -> Option<PathBuf> {
    return cache_home().map(|cache| return cache.join("statement-spacing").join("replicas"));
}

// Test suites build throwaway workspaces in the system temporary directory; they
// must not accumulate persistent replicas in the user's cache.
fn is_ephemeral_root(root: &Path) -> bool {
    let root = workspace::canonical(root).unwrap_or_else(|_| return root.to_path_buf());
    let temporary = env::temp_dir();
    let temporary = workspace::canonical(&temporary).unwrap_or(temporary);
    let shared: &[&str] = if cfg!(unix) {
        &["/tmp", "/var/tmp"]
    } else {
        &[]
    };

    return root.starts_with(&temporary)
        || shared
            .iter()
            .any(|directory| return root.starts_with(directory));
}

fn now_unix() -> u64 {
    return SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| return elapsed.as_secs());
}

fn private_directory(path: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)?;

    let info = fs::symlink_metadata(path)?;
    if !info.is_dir() {
        return Err(failure(format!(
            "expected a non-symlinked directory: {}",
            path.display()
        )));
    }
    return Ok(());
}

// Another run holding the lock is using or pruning this replica.
fn try_lock(base: &Path) -> Option<File> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(base.join(LOCK_FILE))
        .ok()?;

    lock.try_lock().ok()?;
    return Some(lock);
}

// Every refusal falls back to an ephemeral replica, which is always correct.
fn persistent_base(replicas: &Path, root: &Path, prefix: &Path) -> Option<(PathBuf, Owner, File)> {
    let root = workspace::canonical(root).ok()?;
    let owner = Owner {
        root: root.to_str()?.to_owned(),
        prefix: prefix.to_str()?.to_owned(),
        last_used: now_unix(),
    };

    private_directory(replicas).ok()?;
    let replicas = workspace::canonical(replicas).ok()?;

    if replicas.starts_with(&root) || root.starts_with(&replicas) {
        return None;
    }

    // Tools in the replica would inherit configuration or a repository above it.
    if workspace::inherited_config(&replicas, true).is_some() {
        return None;
    }

    let base = replicas.join(workspace::digest(root.as_os_str().as_encoded_bytes()));
    private_directory(&base).ok()?;
    let lock = try_lock(&base)?;

    // A replica recorded for another workspace is never ours to overwrite.
    if read_owner(&base.join(OWNER_FILE)).is_some_and(|stored| return stored.root != owner.root) {
        return None;
    }
    return Some((base, owner, lock));
}

fn sync_persistent(
    root: &Path,
    base: &Path,
    owner: &Owner,
    prefix: &Path,
    original: &Snapshot,
    exclusions: &[PathBuf],
    gitignores: &GitIgnoreStack,
) -> Result<PathBuf> {
    let checkout = base.join(CHECKOUT_DIR);
    let manifest_path = base.join(MANIFEST_FILE);
    let owned = read_owner(&base.join(OWNER_FILE)).is_some_and(|stored| {
        return stored.root == owner.root && stored.prefix == owner.prefix;
    });
    let reusable = owned && fs::symlink_metadata(&checkout).is_ok_and(|info| return info.is_dir());
    let previous = reusable
        .then(|| return read_manifest(&manifest_path))
        .flatten();

    let entries = if let Some(previous) = previous {
        sync_incremental(root, &checkout, prefix, original, &previous)?
    } else {
        remove_path(&manifest_path)?;
        remove_path(&checkout)?;
        workspace::copy_snapshot(
            root,
            &checkout.join(prefix),
            original,
            exclusions,
            gitignores,
        )?;

        record(
            &checkout.join(prefix),
            original,
            &Manifest::new(),
            &HashSet::new(),
        )?
    };

    atomic_json(&manifest_path, &manifest_json(&entries))?;
    return Ok(checkout);
}

fn sync_incremental(
    root: &Path,
    checkout: &Path,
    prefix: &Path,
    original: &Snapshot,
    previous: &Manifest,
) -> Result<Manifest> {
    let replica = checkout.join(prefix);
    let mut expected = HashMap::new();
    let mut required: HashSet<PathBuf> = prefix
        .ancestors()
        .filter(|directory| return !directory.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .collect();

    for (name, state) in original {
        let relative = prefix.join(workspace::safe_relative(name)?);
        required.extend(
            relative
                .ancestors()
                .skip(1)
                .filter(|directory| return !directory.as_os_str().is_empty())
                .map(Path::to_path_buf),
        );

        expected.insert(relative, (name.as_str(), state));
    }

    let mut kept = HashSet::new();

    let mut pending = vec![checkout.to_path_buf()];

    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            let relative = path.strip_prefix(checkout)?;
            let info = fs::symlink_metadata(&path)?;
            if info.is_dir() {
                if required.contains(relative) {
                    pending.push(path);
                } else {
                    fs::remove_dir_all(&path)?;
                }

                continue;
            }

            let current = expected.get(relative).filter(|(name, state)| {
                return unchanged(&path, &info, state, previous.get(*name));
            });
            if let Some((name, _)) = current {
                kept.insert(*name);
            } else {
                fs::remove_file(&path)?;
            }
        }
    }

    let mut verified = HashSet::new();
    let mut regular = Vec::new();

    for (name, state) in original {
        if kept.contains(name.as_str()) {
            continue;
        }

        let relative = workspace::safe_relative(name)?;
        let parent = relative
            .parent()
            .ok_or_else(|| return failure("replica file has no parent"))?;

        if verified.insert(parent.to_path_buf()) {
            workspace::assert_no_symlink(root, &root.join(parent))?;
            fs::create_dir_all(replica.join(parent))?;
        }

        if let Some(link) = &state.link {
            if fs::read_link(root.join(&relative))? != *link {
                return Err(failure(format!("source changed while copying: {name}")));
            }

            let destination = replica.join(&relative);
            #[cfg(unix)]
            symlink(link, destination)?;
            #[cfg(windows)]
            symlink_file(link, destination)?;
        } else {
            regular.push((name.as_str(), relative, state));
        }
    }

    file_chunks(&mut regular, |chunk| {
        for (name, relative, state) in chunk {
            let data = workspace::read_regular(&root.join(&*relative))?;
            if workspace::digest(&data) != state.digest {
                return Err(failure(format!("source changed while copying: {name}")));
            }

            let mut output = File::create_new(replica.join(&*relative))?;
            output.write_all(&data)?;
            #[cfg(unix)]
            output.set_permissions(fs::Permissions::from_mode(state.mode))?;
        }

        return Ok(());
    })?;

    return record(&replica, original, previous, &kept);
}

fn record(
    replica: &Path,
    original: &Snapshot,
    previous: &Manifest,
    kept: &HashSet<&str>,
) -> Result<Manifest> {
    let mut entries = Manifest::new();
    for (name, state) in original {
        if kept.contains(name.as_str())
            && let Some(entry) = previous.get(name)
        {
            entries.insert(name.clone(), entry.clone());
            continue;
        }

        let info = fs::symlink_metadata(replica.join(workspace::safe_relative(name)?))?;

        if let Some(entry) = entry_for(state, &info) {
            entries.insert(name.clone(), entry);
        }
    }

    return Ok(entries);
}

fn unchanged(path: &Path, info: &fs::Metadata, state: &FileState, entry: Option<&Entry>) -> bool {
    if let Some(link) = &state.link {
        return info.file_type().is_symlink()
            && fs::read_link(path).is_ok_and(|target| return target == *link);
    }
    return info.is_file()
        && info.len() == state.size
        && file_mode(info) == state.mode
        && entry.is_some_and(|entry| {
            return entry.link.is_none()
                && entry.digest == state.digest
                && entry.size == state.size
                && entry.mode == state.mode
                && Some(entry.mtime) == modified(info)
                && entry.inode == inode(info)
                && entry.ctime == changed(info);
        });
}

fn observe(path: &Path, info: &fs::Metadata, state: &FileState) -> Result<Option<Entry>> {
    if let Some(link) = &state.link {
        let matches = info.file_type().is_symlink() && fs::read_link(path)? == *link;
        return Ok(matches.then(|| return entry_for(state, info)).flatten());
    }

    if !info.is_file() || info.len() != state.size || file_mode(info) != state.mode {
        return Ok(None);
    }

    let data = workspace::read_regular(path)?;
    let after = fs::symlink_metadata(path)?;
    let stable = after.len() == info.len()
        && modified(&after) == modified(info)
        && inode(&after) == inode(info)
        && changed(&after) == changed(info);

    return Ok((stable && workspace::digest(&data) == state.digest)
        .then(|| return entry_for(state, &after))
        .flatten());
}

fn entry_for(state: &FileState, info: &fs::Metadata) -> Option<Entry> {
    return Some(Entry {
        digest: state.digest.clone(),
        mode: state.mode,
        size: state.size,
        link: state
            .link
            .as_ref()
            .map(|link| return link.to_string_lossy().into_owned()),
        mtime: modified(info)?,
        inode: inode(info),
        ctime: changed(info),
    });
}

#[cfg(unix)]
fn inode(info: &fs::Metadata) -> (u64, u64) {
    return (info.dev(), info.ino());
}

#[cfg(unix)]
fn changed(info: &fs::Metadata) -> (i64, i64) {
    return (info.ctime(), info.ctime_nsec());
}

#[cfg(windows)]
fn inode(_info: &fs::Metadata) -> (u64, u64) {
    return (0, 0);
}

#[cfg(windows)]
fn changed(_info: &fs::Metadata) -> (i64, i64) {
    return (0, 0);
}

fn modified(info: &fs::Metadata) -> Option<(i64, u32)> {
    return match info.modified().ok()?.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => Some((
            i64::try_from(elapsed.as_secs()).ok()?,
            elapsed.subsec_nanos(),
        )),
        Err(error) => {
            let before = error.duration();
            Some((
                i64::try_from(before.as_secs()).ok()?.checked_neg()?,
                before.subsec_nanos(),
            ))
        }
    };
}

#[cfg(unix)]
fn file_mode(info: &fs::Metadata) -> u32 {
    return info.permissions().mode() & 0o7777;
}

#[cfg(windows)]
fn file_mode(_info: &fs::Metadata) -> u32 {
    return 0o644;
}

fn remove_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_dir() => fs::remove_dir_all(path)?,
        Ok(_) => fs::remove_file(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    return Ok(());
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

        return tasks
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
                        return failure(format!("replica file worker panicked: {message}"));
                    })
                    .and_then(|outcome| return outcome);
            })
            .collect::<Vec<_>>()
            .into_iter()
            .collect();
    });
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = workspace::read_regular(path).ok()?;
    return serde_json::from_slice(&bytes).ok();
}

fn read_owner(path: &Path) -> Option<Owner> {
    let value = read_json(path)?;

    if value.get("schema")?.as_u64()? != SCHEMA {
        return None;
    }
    return Some(Owner {
        root: value.get("root")?.as_str()?.to_owned(),
        prefix: value.get("prefix")?.as_str()?.to_owned(),
        last_used: value.get("last_used_unix")?.as_u64()?,
    });
}

fn write_owner(base: &Path, owner: &Owner) -> Result<()> {
    return atomic_json(
        &base.join(OWNER_FILE),
        &json!({
            "schema": SCHEMA,
            "root": owner.root,
            "prefix": owner.prefix,
            "last_used_unix": owner.last_used,
        }),
    );
}

fn read_manifest(path: &Path) -> Option<Manifest> {
    let value = read_json(path)?;

    if value.get("schema")?.as_u64()? != MANIFEST_SCHEMA {
        return None;
    }

    let mut manifest = Manifest::new();

    for (name, entry) in value.get("files")?.as_object()? {
        let link = match entry.get("link")? {
            Value::Null => None,
            link => Some(link.as_str()?.to_owned()),
        };
        manifest.insert(
            name.clone(),
            Entry {
                digest: entry.get("digest")?.as_str()?.to_owned(),
                mode: u32::try_from(entry.get("mode")?.as_u64()?).ok()?,
                size: entry.get("size")?.as_u64()?,
                link,
                mtime: (
                    entry.get("mtime_secs")?.as_i64()?,
                    u32::try_from(entry.get("mtime_nanos")?.as_u64()?).ok()?,
                ),
                inode: (entry.get("dev")?.as_u64()?, entry.get("ino")?.as_u64()?),
                ctime: (
                    entry.get("ctime_secs")?.as_i64()?,
                    entry.get("ctime_nanos")?.as_i64()?,
                ),
            },
        );
    }

    return Some(manifest);
}

fn manifest_json(manifest: &Manifest) -> Value {
    let files: Map<String, Value> = manifest
        .iter()
        .map(|(name, entry)| {
            return (
                name.clone(),
                json!({
                    "digest": entry.digest,
                    "mode": entry.mode,
                    "size": entry.size,
                    "link": entry.link,
                    "mtime_secs": entry.mtime.0,
                    "mtime_nanos": entry.mtime.1,
                    "dev": entry.inode.0,
                    "ino": entry.inode.1,
                    "ctime_secs": entry.ctime.0,
                    "ctime_nanos": entry.ctime.1,
                }),
            );
        })
        .collect();

    return json!({ "schema": MANIFEST_SCHEMA, "files": files });
}

fn prune_in(replicas: &Path, now: u64) {
    let Ok(entries) = fs::read_dir(replicas) else {
        return;
    };

    let expired = |last_used: u64| return now.saturating_sub(last_used) > STALE_AFTER_SECS;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(info) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !info.is_dir() {
            continue;
        }

        // A replica in use by another run stays, however old it looks.
        let Some(_lock) = try_lock(&path) else {
            continue;
        };

        let stale = read_owner(&path.join(OWNER_FILE)).map_or_else(
            || {
                return info
                    .modified()
                    .ok()
                    .and_then(|time| return time.duration_since(UNIX_EPOCH).ok())
                    .is_some_and(|elapsed| return expired(elapsed.as_secs()));
            },
            |owner| {
                return matches!(Path::new(&owner.root).try_exists(), Ok(false))
                    || expired(owner.last_used);
            },
        );

        if stale {
            drop(fs::remove_dir_all(&path));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    mod persistent {
        use super::*;

        fn snapshot(root: &Path) -> Result<Snapshot> {
            return workspace::scan(root, 1024 * 1024, &[], &GitIgnoreStack::default(), false);
        }

        fn prepare_at(root: &Path, replicas: &Path) -> Result<ReplicaWorkspace> {
            let original = snapshot(root)?;
            let temporary = tempfile::tempdir()?;
            let replica = prepare_in(
                root,
                temporary.path(),
                &original,
                &[],
                &GitIgnoreStack::default(),
                Some(replicas),
            )?;

            workspace::assert_snapshot(
                &replica.path,
                &original,
                1024 * 1024,
                &[],
                &GitIgnoreStack::default(),
            )?;
            return Ok(replica);
        }

        fn run(root: &Path, replicas: &Path) -> Result<ReplicaWorkspace> {
            let replica = prepare_at(root, replicas)?;

            assert!(replica.persistent);
            return Ok(replica);
        }

        fn stamp(path: &Path) -> Result<(u64, i64, i64)> {
            let info = fs::symlink_metadata(path)?;
            return Ok((info.ino(), info.mtime(), info.mtime_nsec()));
        }

        fn source(fixture: &tempfile::TempDir) -> Result<(PathBuf, PathBuf)> {
            let root = workspace::canonical(fixture.path())?.join("source");
            fs::create_dir_all(root.join("src"))?;
            fs::write(root.join("src/lib.rs"), "pub fn original() {}\n")?;
            fs::write(root.join("src/main.rs"), "fn main() {}\n")?;
            return Ok((root, fixture.path().join("replicas")));
        }

        #[test]
        fn incremental_sync_preserves_unchanged_mtimes_and_updates_modified_added_deleted()
        -> Result<()> {
            let fixture = tempfile::tempdir()?;
            let root = workspace::canonical(fixture.path())?.join("source");
            let replicas = fixture.path().join("replicas");

            fs::create_dir_all(root.join("src/nested"))?;
            fs::write(root.join("src/lib.rs"), "pub fn kept() {}\n")?;
            fs::write(root.join("src/nested/keep.rs"), "pub fn nested() {}\n")?;
            fs::write(root.join("src/edit.rs"), "pub fn before() {}\n")?;
            fs::write(root.join("src/gone.rs"), "pub fn gone() {}\n")?;
            fs::write(root.join("run.sh"), "#!/bin/sh\n")?;
            fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o644))?;
            symlink("lib.rs", root.join("src/alias.rs"))?;

            let first = run(&root, &replicas)?.path;
            let untouched = ["src/lib.rs", "src/nested/keep.rs"];
            let stamps = untouched
                .iter()
                .map(|name| return stamp(&first.join(name)))
                .collect::<Result<Vec<_>>>()?;

            fs::write(first.join("junk.txt"), "left by a build script")?;
            fs::create_dir_all(first.join("generated/empty"))?;

            let second = run(&root, &replicas)?.path;

            assert_eq!(second, first);
            assert!(!second.join("junk.txt").exists());
            assert!(!second.join("generated").exists());
            for (name, expected) in untouched.iter().zip(&stamps) {
                assert_eq!(stamp(&second.join(name))?, *expected, "{name}");
            }

            fs::write(root.join("src/edit.rs"), "pub fn after_edit() {}\n")?;
            fs::write(root.join("src/added.rs"), "pub fn added() {}\n")?;
            fs::remove_file(root.join("src/gone.rs"))?;
            fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755))?;
            fs::remove_file(root.join("src/alias.rs"))?;
            symlink("edit.rs", root.join("src/alias.rs"))?;

            let third = run(&root, &replicas)?.path;

            assert_eq!(
                fs::read_to_string(third.join("src/edit.rs"))?,
                "pub fn after_edit() {}\n"
            );
            assert_eq!(
                fs::read_to_string(third.join("src/added.rs"))?,
                "pub fn added() {}\n"
            );
            assert!(!third.join("src/gone.rs").exists());
            assert_eq!(
                fs::metadata(third.join("run.sh"))?.permissions().mode() & 0o7777,
                0o755
            );
            assert_eq!(
                fs::read_link(third.join("src/alias.rs"))?,
                Path::new("edit.rs")
            );

            for (name, expected) in untouched.iter().zip(&stamps) {
                assert_eq!(stamp(&third.join(name))?, *expected, "{name}");
            }

            let rewritten = stamp(&third.join("src/edit.rs"))?;
            let fourth = run(&root, &replicas)?.path;

            assert_eq!(stamp(&fourth.join("src/edit.rs"))?, rewritten);
            return Ok(());
        }

        #[test]
        fn tampered_replica_file_is_detected_and_resynced() -> Result<()> {
            let fixture = tempfile::tempdir()?;
            let (root, replicas) = source(&fixture)?;
            let first = run(&root, &replicas)?.path;
            fs::write(first.join("src/lib.rs"), "pub fn original() {} // grown\n")?;

            let second = run(&root, &replicas)?.path;

            assert_eq!(
                fs::read_to_string(second.join("src/lib.rs"))?,
                "pub fn original() {}\n"
            );

            let same_size = second.join("src/main.rs");
            let mtime = fs::metadata(&same_size)?.modified()?;
            fs::write(&same_size, "fn mian() {}\n")?;
            File::options()
                .write(true)
                .open(&same_size)?
                .set_modified(mtime - Duration::from_secs(5))?;

            let third = run(&root, &replicas)?;
            assert_eq!(
                fs::read_to_string(third.path.join("src/main.rs"))?,
                "fn main() {}\n"
            );

            fs::write(third.path.join("src/lib.rs"), "pub fn edited() {}\n")?;
            let edited = snapshot(&third.path)?;
            save_manifest(&third, &edited)?;
            let base = third
                .base
                .clone()
                .ok_or_else(|| return failure("no base"))?;
            let saved = read_manifest(&base.join(MANIFEST_FILE))
                .ok_or_else(|| return failure("manifest missing"))?;

            assert_eq!(
                saved
                    .get("src/lib.rs")
                    .map(|entry| return entry.digest.as_str()),
                edited
                    .get("src/lib.rs")
                    .map(|state| return state.digest.as_str())
            );

            let third_path = third.path.clone();
            drop(third);

            let fourth = run(&root, &replicas)?.path;

            assert_eq!(fourth, third_path);
            assert_eq!(
                fs::read_to_string(fourth.join("src/lib.rs"))?,
                "pub fn original() {}\n"
            );
            return Ok(());
        }

        #[test]
        fn same_size_edit_with_restored_mtime_is_detected() -> Result<()> {
            let fixture = tempfile::tempdir()?;
            let (root, replicas) = source(&fixture)?;
            let replica = run(&root, &replicas)?.path;
            let file = replica.join("src/main.rs");
            let mtime = fs::metadata(&file)?.modified()?;

            fs::write(&file, "fn mian() {}\n")?;
            File::options()
                .write(true)
                .open(&file)?
                .set_modified(mtime)?;

            assert_eq!(fs::metadata(&file)?.modified()?, mtime);

            let resynced = run(&root, &replicas)?.path;

            assert_eq!(resynced, replica);
            assert_eq!(fs::read_to_string(&file)?, "fn main() {}\n");
            return Ok(());
        }

        #[test]
        fn foreign_replica_is_never_reused_or_deleted() -> Result<()> {
            let fixture = tempfile::tempdir()?;
            let (root, replicas) = source(&fixture)?;
            let replica = run(&root, &replicas)?;
            let base = replica
                .base
                .clone()
                .ok_or_else(|| return failure("no base"))?;

            let path = replica.path.clone();
            drop(replica);

            let foreign =
                r#"{"schema": 1, "root": "/elsewhere", "prefix": "", "last_used_unix": 0}"#;
            fs::write(base.join(OWNER_FILE), foreign)?;
            fs::write(path.join("src/lib.rs"), "pub fn theirs() {}\n")?;

            let ephemeral = prepare_at(&root, &replicas)?;
            assert!(!ephemeral.persistent);
            assert_ne!(ephemeral.path, path);
            assert_eq!(fs::read_to_string(base.join(OWNER_FILE))?, foreign);
            assert_eq!(
                fs::read_to_string(path.join("src/lib.rs"))?,
                "pub fn theirs() {}\n"
            );
            return Ok(());
        }

        #[test]
        fn locked_or_configured_destinations_fall_back_to_ephemeral() -> Result<()> {
            let fixture = tempfile::tempdir()?;
            let (root, replicas) = source(&fixture)?;
            let held = run(&root, &replicas)?;

            assert!(!prepare_at(&root, &replicas)?.persistent);

            drop(held);

            assert!(prepare_at(&root, &replicas)?.persistent);

            // Cargo and rustfmt in the replica would read configuration above it.
            let nested = fixture.path().join("configured/replicas");
            fs::create_dir_all(&nested)?;

            fs::write(fixture.path().join("configured/rustfmt.toml"), "")?;

            assert!(!prepare_at(&root, &nested)?.persistent);
            return Ok(());
        }
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn ephemeral_tempdir_root_does_not_persist() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let root = workspace::canonical(fixture.path())?.join("source");
        let temporary = fixture.path().join("run");

        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(&temporary)?;

        fs::write(root.join("src/lib.rs"), "pub fn run() {}\n")?;
        assert!(is_ephemeral_root(&root));

        let sources = GitIgnoreStack::default();
        let original = workspace::scan(&root, 1024, &[], &sources, false)?;
        let replica = prepare(&root, &temporary, &original, &[], &sources, true)?;
        assert!(!replica.persistent);
        assert!(replica.base.is_none());
        assert!(replica.path.starts_with(workspace::canonical(&temporary)?));

        workspace::assert_snapshot(&replica.path, &original, 1024, &[], &sources)?;
        save_manifest(&replica, &original)?;
        return Ok(());
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "Assertions define test failure; Result propagates fallible filesystem fixture operations."
    )]
    #[test]
    fn prune_removes_deleted_root_and_expired_replicas() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let replicas = fixture.path().join("replicas");
        let live_root = fixture.path().join("live");
        let outside = fixture.path().join("outside");

        fs::create_dir_all(&live_root)?;
        fs::create_dir_all(outside.join("data"))?;

        let now = now_unix();
        let live = live_root.to_string_lossy().into_owned();

        for (name, root, last_used) in [
            (
                "deleted",
                "/nonexistent/statement-spacing-root".to_owned(),
                now,
            ),
            ("expired", live.clone(), now - 31 * 86_400),
            ("fresh", live, now - 86_400),
        ] {
            let base = replicas.join(name);
            fs::create_dir_all(base.join(CHECKOUT_DIR))?;
            write_owner(
                &base,
                &Owner {
                    root,
                    prefix: String::new(),
                    last_used,
                },
            )?;
        }

        symlink(&outside, replicas.join("linked"))?;
        prune_in(&replicas, now);
        assert!(!replicas.join("deleted").exists());
        assert!(!replicas.join("expired").exists());
        assert!(replicas.join("fresh/workspace").is_dir());
        assert!(outside.join("data").is_dir());
        return Ok(());
    }
}
