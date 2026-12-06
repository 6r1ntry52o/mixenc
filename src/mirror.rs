//! Mirroring one root (a repository, or an include folder outside it) into its mirror folder.
//!
//! - Files whose size and time did not change are not read again.
//! - Files gone from the root are removed from the mirror first, so that a rename that changes only
//!   the case of a name does not remove the new file.
//! - Each mirror is checked (invariants 3 and 4) before it is written; a file that fails is listed
//!   and gets no mirror, so clangd never reads a wrong one.
//! - A file the judgement cannot decide waits for the override table; it is listed, not guessed.
//! - A file that could not be read or written is listed with the reason and tried again next time.
//! - Files in the mirror that no original stands for are removed (invariant 2).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::config::ReadAs;
use crate::index::{FileState, Index, MirrorState, Problem, STATE_DIR};
use crate::judge::{self, Encoding};
use crate::{convert, fsx, paths};

#[derive(Clone, Debug)]
pub struct Root {
    pub source: PathBuf,
    pub mirror: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub files: usize,
    pub written: usize,
    pub removed: usize,
    /// Mirror files changed or removed by hand while their original stayed the same, written again.
    pub repaired: usize,
    pub not_mirrored: Vec<(String, Problem)>,
    /// Files mirrored by an estimate (ambiguous between CP932 and EUC-JP, no override).
    pub estimated: usize,
}

/// Names at the root of a mirror that are not mirrored files: mixenc's state, the mirror database,
/// its clangd settings and clangd's index. Originals with these names are left out.
pub fn is_reserved(rel: &str) -> bool {
    let first = rel.split('/').next().unwrap_or_default();
    first.eq_ignore_ascii_case(STATE_DIR)
        || first.eq_ignore_ascii_case(".cache")
        || rel.eq_ignore_ascii_case("compile_commands.json")
        || rel.eq_ignore_ascii_case(".clangd")
}

/// How a file is read: as the override says, else as judged when the judgement decides it.
pub fn wanted_read_as(judged: Encoding, read_as: Option<ReadAs>) -> Option<Encoding> {
    match read_as {
        Some(ReadAs::Skip) => None,
        Some(ReadAs::Encoding(e)) => Some(e),
        None => judged.is_decided().then_some(judged),
    }
}

/// A mirror remembers its original (its index, and a repository's mirror its `repo.json` too): a
/// mirror folder that holds another original's mirror is not written, so that a mistake in the
/// settings cannot turn one mirror into another (the sync would remove the other's files). Nothing
/// there yet: it is free.
pub fn check_owner(root: &Root) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Owner {
        source: String,
    }
    let state = root.mirror.join(STATE_DIR);
    let owner = [Index::path(&root.mirror), state.join("repo.json")]
        .iter()
        .filter_map(|p| fs::read_to_string(p).ok())
        .find_map(|text| serde_json::from_str::<Owner>(&text).ok());
    let Some(owner) = owner else { return Ok(()) };
    if paths::key(&owner.source) != paths::key(&root.source.to_string_lossy()) {
        anyhow::bail!(
            "{} is the mirror of {}, not of {}: give this one a mirror of its own in the settings, or remove that folder if its original is gone (a mirror can be made again)",
            paths::display(&root.mirror),
            owner.source,
            paths::display(&root.source)
        );
    }
    Ok(())
}

/// Mirrors `files` (relative to the root, with `/`) and removes what is no longer among them.
pub fn sync(root: &Root, files: Vec<String>, read_as: &(dyn Fn(&Path) -> Option<ReadAs> + Sync)) -> Result<Outcome> {
    check_owner(root)?;
    let state_dir = root.mirror.join(STATE_DIR);
    fs::create_dir_all(&state_dir).with_context(|| format!("creating {}", paths::display(&state_dir)))?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(state_dir.join("lock"))?;
    lock.lock().context("waiting for another mixenc on this mirror")?;
    let tmp = state_dir.join("tmp");
    let _ = fs::remove_dir_all(&tmp);

    let mut index = Index::load(&root.mirror, &root.source);
    let current = index.is_current();
    let files: Vec<String> = files.into_iter().filter(|f| !is_reserved(f)).collect();
    let mut outcome = Outcome { files: files.len(), ..Outcome::default() };

    let wanted: HashSet<&str> = files.iter().map(String::as_str).collect();
    let gone: Vec<String> = index.files.keys().filter(|k| !wanted.contains(k.as_str())).cloned().collect();
    for rel in gone {
        let target = paths::join_rel(&root.mirror, &rel);
        if fsx::remove(&target).is_ok() {
            if let Some(parent) = target.parent() {
                fsx::remove_empty_parents(parent, &root.mirror);
            }
            index.files.remove(&rel);
            outcome.removed += 1;
        }
    }

    let steps: Vec<(&String, Step)> =
        files.par_iter().map(|rel| (rel, step(root, rel, index.files.get(rel), current, read_as, &tmp))).collect();
    let mut deferred = Vec::new();
    for (rel, step) in steps {
        match step {
            Step::Unchanged => {}
            Step::Gone => {
                index.files.remove(rel);
            }
            Step::State(state, kind) => {
                match kind {
                    Kind::Written => outcome.written += 1,
                    Kind::Repaired => outcome.repaired += 1,
                    Kind::Same => {}
                }
                index.files.insert(rel.clone(), *state);
            }
            Step::Deferred(state, bytes) => deferred.push((rel, state, bytes)),
        }
    }
    for (rel, mut state, bytes) in deferred {
        let guess = folder_guess(&index, rel);
        state.guess = Some(guess);
        let prev = index.files.get(rel).cloned();
        if let Step::State(state, kind) = write_mirror(root, rel, *state, &bytes, guess, prev.as_ref(), &tmp) {
            match kind {
                Kind::Written => outcome.written += 1,
                Kind::Repaired => outcome.repaired += 1,
                Kind::Same => {}
            }
            index.files.insert(rel.clone(), *state);
        }
    }
    for (rel, state) in &index.files {
        if let Some(problem) = &state.problem {
            outcome.not_mirrored.push((rel.clone(), problem.clone()));
        }
        if state.guess.is_some() && state.mirror.is_some() {
            outcome.estimated += 1;
        }
    }

    outcome.removed += remove_extras(root, &index)?;
    index.mixenc = env!("CARGO_PKG_VERSION").to_string();
    index.save(&root.mirror)?;
    let _ = fs::remove_dir_all(&tmp);
    Ok(outcome)
}

/// Mirrors only `files` (relative to the root, with `/`), as the entry does when an editor opens or
/// saves one. A file that is no longer there loses its mirror; the other files are left alone.
pub fn sync_files(
    root: &Root,
    files: &[String],
    read_as: &(dyn Fn(&Path) -> Option<ReadAs> + Sync),
) -> Result<Outcome> {
    check_owner(root)?;
    let state_dir = root.mirror.join(STATE_DIR);
    fs::create_dir_all(&state_dir).with_context(|| format!("creating {}", paths::display(&state_dir)))?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(state_dir.join("lock"))?;
    lock.lock().context("waiting for another mixenc on this mirror")?;
    let tmp = state_dir.join("tmp");

    let mut index = Index::load(&root.mirror, &root.source);
    let current = index.is_current();
    let mut outcome = Outcome { files: files.len(), ..Outcome::default() };
    let mut changed = false;
    for rel in files.iter().filter(|f| !is_reserved(f)) {
        match step(root, rel, index.files.get(rel), current, read_as, &tmp) {
            Step::Unchanged => {}
            Step::Gone => {
                let target = paths::join_rel(&root.mirror, rel);
                fsx::remove(&target).with_context(|| format!("removing {}", paths::display(&target)))?;
                if index.files.remove(rel).is_some() {
                    outcome.removed += 1;
                    changed = true;
                }
            }
            step @ (Step::State(..) | Step::Deferred(..)) => {
                let (state, kind) = match step {
                    Step::Deferred(mut state, bytes) => {
                        let guess = folder_guess(&index, rel);
                        state.guess = Some(guess);
                        match write_mirror(root, rel, *state, &bytes, guess, index.files.get(rel), &tmp) {
                            Step::State(state, kind) => (state, kind),
                            _ => continue,
                        }
                    }
                    Step::State(state, kind) => (state, kind),
                    _ => continue,
                };
                match kind {
                    Kind::Written => outcome.written += 1,
                    Kind::Repaired => outcome.repaired += 1,
                    Kind::Same => {}
                }
                if let Some(problem) = &state.problem {
                    outcome.not_mirrored.push((rel.clone(), problem.clone()));
                }
                index.files.insert(rel.clone(), *state);
                changed = true;
            }
        }
    }
    if changed {
        index.save(&root.mirror)?;
    }
    Ok(outcome)
}

/// What the index says about one file of a root.
pub fn file_state(root: &Root, rel: &str) -> Option<FileState> {
    Index::load(&root.mirror, &root.source).files.get(rel).cloned()
}

enum Step {
    Unchanged,
    /// The original is not a file any more.
    Gone,
    State(Box<FileState>, Kind),
    /// Ambiguous between CP932 and EUC-JP, and its text does not tell: its folder decides once
    /// the other files are judged.
    Deferred(Box<FileState>, Vec<u8>),
}

enum Kind {
    /// The mirror on disk already matched.
    Same,
    Written,
    Repaired,
}

fn step(
    root: &Root,
    rel: &str,
    prev: Option<&FileState>,
    current: bool,
    read_as: &(dyn Fn(&Path) -> Option<ReadAs> + Sync),
    tmp: &Path,
) -> Step {
    let source = paths::join_rel(&root.source, rel);
    let target = paths::join_rel(&root.mirror, rel);
    let meta = match fs::metadata(&source) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Step::Gone,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Step::Gone,
        Err(err) => return unreadable(prev, &source, &target, err),
    };
    let (size, mtime) = (meta.len(), fsx::mtime(&meta));
    let override_ = read_as(&source);

    if let Some(prev) = prev
        && current
        && prev.size == size
        && prev.mtime == mtime
        && !prev.problem.as_ref().is_some_and(Problem::retries)
        && wanted_read_as(prev.judged, override_) == prev.read_as
        && mirror_intact(&target, prev.mirror.as_ref())
    {
        return Step::Unchanged;
    }

    let bytes = match read_held(&source) {
        Ok(bytes) => bytes,
        Err(err) => return unreadable(prev, &source, &target, err),
    };
    let sha256 = fsx::sha256(&bytes);
    let same_original = prev.is_some_and(|p| p.sha256 == sha256);
    let judged = match prev {
        Some(p) if current && same_original => p.judged,
        _ => judge::judge(&bytes),
    };
    let mut state = FileState {
        size,
        mtime,
        sha256,
        judged,
        read_as: wanted_read_as(judged, override_),
        traps: 0,
        guess: None,
        mirror: None,
        problem: None,
    };
    let Some(encoding) = state.read_as else {
        state.problem = Some(match override_ {
            Some(ReadAs::Skip) => Problem::Skipped,
            _ if judged == Encoding::Binary => Problem::Binary,
            _ => Problem::Undecided,
        });
        return no_mirror(state, &target);
    };
    // A person's reading that does not take every byte is not used: the mirror would hold what the
    // file does not say (`�\`, the 0x5C trap back at a line's end).
    if let Some(ReadAs::Encoding(reading)) = override_
        && !convert::fits(&bytes, reading)
    {
        let fit: Vec<&str> = convert::fitting(&bytes).into_iter().map(Encoding::name).collect();
        state.read_as = None;
        state.problem = Some(Problem::OverrideMismatch(if fit.is_empty() {
            format!("{} does not read every byte, and no other reading does", reading.name())
        } else {
            format!("{} does not read every byte; it reads as {}", reading.name(), fit.join(", "))
        }));
        return no_mirror(state, &target);
    }
    let encoding = if encoding == Encoding::AmbiguousCp932EucJp {
        match judge::estimate_cp932_eucjp(&bytes) {
            Some(guess) => {
                state.guess = Some(guess);
                guess
            }
            None => return Step::Deferred(Box::new(state), bytes),
        }
    } else {
        encoding
    };
    write_mirror(root, rel, state, &bytes, encoding, prev, tmp)
}

/// Converts `bytes` read as `encoding`, checks the result and writes the mirror of `rel`.
fn write_mirror(
    root: &Root,
    rel: &str,
    mut state: FileState,
    bytes: &[u8],
    encoding: Encoding,
    prev: Option<&FileState>,
    tmp: &Path,
) -> Step {
    let target = paths::join_rel(&root.mirror, rel);
    let same_original = prev.is_some_and(|p| p.sha256 == state.sha256);
    let Some(mirror) = convert::to_utf8(bytes, encoding) else {
        state.problem = Some(Problem::Undecided);
        return no_mirror(state, &target);
    };
    if let Err(violation) = convert::check(bytes, encoding, &mirror) {
        state.problem = Some(Problem::Violation(violation.to_string()));
        return no_mirror(state, &target);
    }
    state.traps = convert::traps(bytes, encoding);
    let mirror_sha256 = fsx::sha256(&mirror);

    let prev_mirror = prev.and_then(|p| p.mirror.as_ref());
    if let Some(m) = prev_mirror
        && m.sha256 == mirror_sha256
        && mirror_intact(&target, Some(m))
    {
        state.mirror = Some(m.clone());
        return Step::State(Box::new(state), Kind::Same);
    }
    // The original is as it was, yet its mirror is not: someone changed or removed the mirror.
    let repaired = same_original && prev_mirror.is_some();
    match fsx::write_replace(tmp, &target, &mirror, true).and_then(|()| fs::metadata(&target)) {
        Ok(meta) => {
            state.mirror = Some(MirrorState { size: meta.len(), mtime: fsx::mtime(&meta), sha256: mirror_sha256 });
            Step::State(Box::new(state), if repaired { Kind::Repaired } else { Kind::Written })
        }
        Err(err) => {
            state.problem = Some(Problem::WriteFailed(describe(&target, &err)));
            no_mirror(state, &target)
        }
    }
}

/// The reading of a deferred file: what most files of its folder with a known CP932 or EUC-JP
/// reading are (by judgement or a person's override), else of the folder above, up to the root;
/// CP932 when none tells (MSVC reads a file without a BOM so on Japanese Windows).
fn folder_guess(index: &Index, rel: &str) -> Encoding {
    let parent = |path: &str| path.rsplit_once('/').map(|(dir, _)| dir.to_string());
    let mut dir = parent(rel);
    loop {
        let (mut cp932, mut euc) = (0usize, 0usize);
        for (other, state) in &index.files {
            if other == rel || parent(other) != dir {
                continue;
            }
            match state.read_as {
                Some(Encoding::Cp932) => cp932 += 1,
                Some(Encoding::EucJp) => euc += 1,
                _ => {}
            }
        }
        if cp932 != euc {
            return if euc > cp932 { Encoding::EucJp } else { Encoding::Cp932 };
        }
        match dir {
            Some(d) => dir = parent(&d),
            None => return Encoding::Cp932,
        }
    }
}

/// Reads a file, waiting a little and trying again while another program holds it (Visual
/// Studio, a build, a virus scanner): about a second and a half in all.
fn read_held(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut wait = 50;
    loop {
        match fs::read(path) {
            Err(err) if is_held(&err) && wait <= 800 => {
                std::thread::sleep(std::time::Duration::from_millis(wait));
                wait *= 2;
            }
            other => return other,
        }
    }
}

/// Another program has the file open (sharing or lock violation), or it is briefly denied.
fn is_held(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(32 | 33 | 5))
}

/// Why a file could not be read or written, by kind, with the programs that hold it when it is in use.
fn describe(path: &Path, err: &std::io::Error) -> String {
    match err.raw_os_error() {
        Some(32 | 33) => {
            let holders: Vec<String> =
                crate::win::holders(path).into_iter().map(|(name, pid)| format!("{name} ({pid})")).collect();
            if holders.is_empty() {
                format!("in use: {err}")
            } else {
                format!("in use by {}: {err}", holders.join(", "))
            }
        }
        Some(5) => format!("access denied: {err}"),
        Some(39 | 112) => format!("disk full: {err}"),
        Some(206) => format!("path too long: {err}"),
        Some(3) if path.as_os_str().len() >= 260 => format!("path too long: {err}"),
        _ => err.to_string(),
    }
}

/// Whether the mirror file is the one the index recorded (or, with none recorded, absent).
pub fn mirror_intact(target: &Path, recorded: Option<&MirrorState>) -> bool {
    match (fs::metadata(target), recorded) {
        (Ok(meta), Some(m)) => meta.len() == m.size && fsx::mtime(&meta) == m.mtime && meta.permissions().readonly(),
        (Err(_), None) => true,
        _ => false,
    }
}

fn no_mirror(state: FileState, target: &Path) -> Step {
    let mut state = state;
    if let Err(err) = fsx::remove(target) {
        state.problem = Some(Problem::WriteFailed(format!("removing the old mirror: {err}")));
    }
    Step::State(Box::new(state), Kind::Same)
}

fn unreadable(prev: Option<&FileState>, source: &Path, target: &Path, err: std::io::Error) -> Step {
    let state = FileState {
        size: 0,
        mtime: 0,
        sha256: String::new(),
        judged: prev.map_or(Encoding::Binary, |p| p.judged),
        read_as: None,
        traps: 0,
        guess: None,
        mirror: None,
        problem: Some(Problem::Unreadable(describe(source, &err))),
    };
    no_mirror(state, target)
}

/// Removes the files in the mirror that no original stands for. Returns how many.
fn remove_extras(root: &Root, index: &Index) -> Result<usize> {
    let keep: HashSet<String> =
        index.files.iter().filter(|(_, s)| s.mirror.is_some()).map(|(rel, _)| rel.to_lowercase()).collect();
    // A folder with an index of its own is another mirror (set inside this one by mistake): left
    // alone. Only folders are looked at, not every file.
    let extras: Vec<String> = fsx::walk_with(&root.mirror, &|rel, is_dir| {
        is_reserved(rel) || (is_dir && Index::exists(&paths::join_rel(&root.mirror, rel)))
    })?
    .into_iter()
    .filter(|rel| !keep.contains(&rel.to_lowercase()))
    .collect();
    for rel in &extras {
        let target = paths::join_rel(&root.mirror, rel);
        fsx::remove(&target).with_context(|| format!("removing {}", paths::display(&target)))?;
        if let Some(parent) = target.parent() {
            fsx::remove_empty_parents(parent, &root.mirror);
        }
    }
    Ok(extras.len())
}

/// The files of the mirror that are not as the index recorded them: changed or removed by hand,
/// not read-only, or with no original (for the doctor; nothing is changed).
pub fn check_mirror(root: &Root, index: &Index) -> Result<Vec<(String, &'static str)>> {
    let mut found = Vec::new();
    for (rel, state) in &index.files {
        let target = paths::join_rel(&root.mirror, rel);
        match (fs::metadata(&target), &state.mirror) {
            (Ok(meta), Some(m)) => {
                if meta.len() != m.size || fsx::mtime(&meta) != m.mtime {
                    found.push((rel.clone(), "changed by hand"));
                } else if !meta.permissions().readonly() {
                    found.push((rel.clone(), "not read-only"));
                }
            }
            (Err(_), Some(_)) => found.push((rel.clone(), "missing")),
            (Ok(_), None) => found.push((rel.clone(), "present though not mirrored")),
            (Err(_), None) => {}
        }
    }
    let known: HashSet<String> = index.files.keys().map(|rel| rel.to_lowercase()).collect();
    for rel in fsx::walk(&root.mirror, &|rel| is_reserved(rel))? {
        if !known.contains(&rel.to_lowercase()) {
            found.push((rel, "no original"));
        }
    }
    Ok(found)
}
