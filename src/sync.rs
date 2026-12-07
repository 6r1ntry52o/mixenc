//! A sync of the workspace, repository by repository:
//! 1. read the repository's database (lazymsbuild's) and see which folders and files it names;
//! 2. mirror the repository (git's files, and the generated files the database names);
//! 3. mirror the include folders outside it (`mirror/_ext/<name>`);
//! 4. write the mirror database (checked by invariant 6) and `repo.json` (the roots and clangd's
//!    `--path-mappings`, for the entry and the doctor);
//! 5. judge the toolchain's headers (invariant 9).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{RepoPaths, Workspace};
use crate::db::{self, Mapper};
use crate::index::STATE_DIR;
use crate::mirror::{self, Outcome, Root};
use crate::{fsx, git, paths, toolchain};

pub const REPO_STATE_VERSION: u32 = 1;

/// What the last sync found about a repository, for the entry and the doctor.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RepoState {
    pub format_version: u32,
    pub source: String,
    pub mirror: String,
    /// The roots it mirrors: the repository first, then the include folders outside it.
    pub roots: Vec<RootState>,
    /// clangd's `--path-mappings` value.
    pub path_mappings: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db: Option<DbState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_db_dir: Option<String>,
    #[serde(default)]
    pub toolchain_dirs: Vec<String>,
    #[serde(default)]
    pub missing_dirs: Vec<String>,
    #[serde(default)]
    pub missing_files: Vec<String>,
    /// What went wrong with the database (an unreadable response file, invariant 6, ...).
    #[serde(default)]
    pub db_problems: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RootState {
    pub source: String,
    pub mirror: String,
    pub external: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DbState {
    pub source: String,
    /// When the original database was read (its time, in nanoseconds since 1970).
    pub source_mtime: u64,
    /// The mirror database, when it was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub entries: usize,
}

impl RepoState {
    pub fn path(mirror: &Path) -> PathBuf {
        mirror.join(STATE_DIR).join("repo.json")
    }

    pub fn load(mirror: &Path) -> Option<RepoState> {
        let text = std::fs::read_to_string(RepoState::path(mirror)).ok()?;
        serde_json::from_str(&text).ok().filter(|s: &RepoState| s.format_version == REPO_STATE_VERSION)
    }

    pub fn roots(&self) -> Vec<Root> {
        self.roots.iter().map(|r| Root { source: PathBuf::from(&r.source), mirror: PathBuf::from(&r.mirror) }).collect()
    }
}

/// The result of syncing one repository.
#[derive(Debug)]
pub struct RepoSync {
    pub name: String,
    pub repo: Outcome,
    pub external: Vec<(Root, Outcome)>,
    pub state: RepoState,
}

/// Where the repository's database is, and lazymsbuild's solution and profile when it says.
pub fn locate_db(repo: &RepoPaths) -> (Option<PathBuf>, Option<PathBuf>, Option<String>) {
    if let Some(db) = &repo.db {
        let file = if db.is_dir() { db.join("compile_commands.json") } else { db.clone() };
        return (Some(file), None, None);
    }
    let lazymsbuild = std::env::var_os("MIXENC_LAZYMSBUILD").unwrap_or_else(|| "lazymsbuild".into());
    let output = Command::new(lazymsbuild).args(["--json", "path", "-C"]).arg(&repo.source).output();
    if let Ok(output) = output
        && output.status.success()
        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
        && let Some(file) = value["db_file"].as_str()
    {
        return (
            Some(PathBuf::from(file)),
            value["solution"].as_str().map(PathBuf::from),
            value["profile"].as_str().map(str::to_string),
        );
    }
    let file = repo.source.join("compile_commands.json");
    (file.is_file().then_some(file), None, None)
}

fn solution_profile_dir(mirror: &Path, solution: &Path, profile: &str) -> PathBuf {
    let hashed = paths::short_name(&solution.to_string_lossy());
    let hash = hashed.rsplit_once('-').map(|(_, hash)| hash).unwrap_or(&hashed);
    let name: String = solution
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(12)
        .collect();
    let solution_name = if name.is_empty() { hash.to_string() } else { format!("{name}-{hash}") };
    mirror.join(STATE_DIR).join("db").join(solution_name).join(profile.replace('|', "_"))
}

pub fn clangd_text(original: Option<&str>, profile_db_dir: Option<&Path>) -> Option<String> {
    let Some(dir) = profile_db_dir else { return original.map(str::to_string) };
    let mut text = original.unwrap_or_default().to_string();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(
        "# >>> mixenc: the configuration lazymsbuild has active (generated; do not edit)\n---\nCompileFlags:\n  CompilationDatabase: ",
    );
    text.push_str(&paths::forward(&paths::display(dir)));
    text.push_str("\n# <<< mixenc\n");
    Some(text)
}

fn write_if_changed(tmp: &Path, target: &Path, bytes: &[u8]) -> Result<()> {
    if std::fs::read(target).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    fsx::write_replace(tmp, target, bytes, false).with_context(|| format!("writing {}", paths::display(target)))
}

fn write_clangd(repo: &RepoPaths, profile_db_dir: Option<&Path>, problems: &mut Vec<String>) -> Result<()> {
    let source = repo.source.join(".clangd");
    let original = match std::fs::read_to_string(&source) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            problems.push(format!("reading {} as UTF-8: {err}", paths::display(&source)));
            None
        }
    };
    let target = repo.mirror.join(".clangd");
    match clangd_text(original.as_deref(), profile_db_dir) {
        Some(text) => write_if_changed(&repo.mirror.join(STATE_DIR).join("tmp"), &target, text.as_bytes()),
        None => fsx::remove(&target).with_context(|| format!("removing {}", paths::display(&target))),
    }
}

pub fn sync_repo(ws: &Workspace, repo: &RepoPaths) -> Result<RepoSync> {
    let mut state = RepoState {
        format_version: REPO_STATE_VERSION,
        source: paths::display(&repo.source),
        mirror: paths::display(&repo.mirror),
        ..RepoState::default()
    };

    let (db_file, solution, profile) = locate_db(repo);
    state.profile = profile.clone();
    let entries = match &db_file {
        Some(file) if file.is_file() => match db::read(file) {
            Ok(entries) => entries,
            Err(err) => {
                state.db_problems.push(format!("{err:#}"));
                Vec::new()
            }
        },
        _ => Vec::new(),
    };
    let analysis = db::analyze(&entries, &repo.source);
    let (external_roots, missing) = external_roots(ws, &analysis);

    let read_as = |abs: &Path| ws.override_for(abs).map(|o| o.read_as);
    let mut files: BTreeSet<String> = git::list_files(&repo.source)?.into_iter().collect();
    files.extend(analysis.repo_files.iter().cloned());
    files.extend(ws.extra_under(&repo.source));
    let repo_root = Root { source: repo.source.clone(), mirror: repo.mirror.clone() };
    let repo_outcome = mirror::sync(&repo_root, files.into_iter().collect(), &read_as)?;

    let mut external = Vec::new();
    for root in external_roots {
        let files =
            fsx::walk(&root.source, &|_| false).with_context(|| format!("listing {}", paths::display(&root.source)))?;
        let outcome = mirror::sync(&root, files, &read_as)?;
        external.push((root, outcome));
    }

    let mut roots = vec![repo_root.clone()];
    roots.extend(external.iter().map(|(r, _)| r.clone()));
    let mapper = Mapper::new(&roots);
    state.roots = roots
        .iter()
        .enumerate()
        .map(|(i, r)| RootState {
            source: paths::display(&r.source),
            mirror: paths::display(&r.mirror),
            external: i > 0,
        })
        .collect();
    state.path_mappings = mapper.path_mappings();
    state.toolchain_dirs = analysis.toolchain_dirs.clone();
    state.missing_dirs = analysis.missing_dirs.clone();
    state.missing_dirs.extend(missing);
    state.missing_files = analysis.missing_files.clone();

    if let Some(file) = &db_file
        && file.is_file()
    {
        let (mirror_entries, problems) = mirror_entries(&entries, &mapper);
        state.db_problems.extend(problems);
        let violations = db::check(&mirror_entries, &mapper);
        let mirror_db = repo.mirror.join("compile_commands.json");
        let profile_dir = profile
            .as_deref()
            .zip(solution.as_deref())
            .map(|(profile, solution)| solution_profile_dir(&repo.mirror, solution, profile));
        let written = if violations.is_empty() {
            let text = serde_json::to_string_pretty(&mirror_entries)? + "\n";
            let tmp = repo.mirror.join(STATE_DIR).join("tmp");
            write_if_changed(&tmp, &mirror_db, text.as_bytes())?;
            if let Some(dir) = &profile_dir {
                write_if_changed(&tmp, &dir.join("compile_commands.json"), text.as_bytes())?;
                state.profile_db_dir = Some(paths::display(dir));
            }
            Some(paths::display(&mirror_db))
        } else {
            state.db_problems.extend(violations.into_iter().map(|v| format!("invariant 6: {v}")));
            None
        };
        state.db = Some(DbState {
            source: paths::display(file),
            source_mtime: std::fs::metadata(file).map(|m| fsx::mtime(&m)).unwrap_or_default(),
            mirror: written,
            profile: profile.clone(),
            entries: entries.len(),
        });
    }
    write_clangd(repo, state.profile_db_dir.as_deref().map(Path::new), &mut state.db_problems)?;

    let text = serde_json::to_string_pretty(&state)? + "\n";
    fsx::write_replace(
        &repo.mirror.join(STATE_DIR).join("tmp"),
        &RepoState::path(&repo.mirror),
        text.as_bytes(),
        false,
    )?;
    toolchain::scan(&state.toolchain_dirs, &ws.state_dir())?;

    Ok(RepoSync { name: repo.name.clone(), repo: repo_outcome, external, state })
}

/// The include folders outside the repository a database names (and the settings' `external`),
/// as roots to mirror; and those that do not exist.
fn external_roots(ws: &Workspace, analysis: &db::Analysis) -> (Vec<Root>, Vec<String>) {
    let mut external_dirs = analysis.external_dirs.clone();
    external_dirs.extend(ws.config.external.iter().map(|e| ws.resolve(e).to_string_lossy().into_owned()));
    external_dirs.extend(ws.extra_outside_dirs());
    let (existing, missing): (Vec<String>, Vec<String>) =
        db::outermost(external_dirs).into_iter().partition(|d| Path::new(d).is_dir());
    let roots = existing
        .into_iter()
        .map(|d| Root {
            mirror: ws.external_root().join(paths::short_name(&d)),
            source: paths::canonical(Path::new(&d)),
        })
        .collect();
    (roots, missing)
}

/// A database's entries with the mirror's paths, spelled as the disk spells them.
fn mirror_entries(entries: &[db::Entry], mapper: &Mapper) -> (Vec<db::Entry>, Vec<String>) {
    let (mut mirror_entries, problems) = db::rewrite(entries, mapper);
    // The database may spell a path in another case than the disk; the editor sends the disk's,
    // and clangd looks the entry up by the path that maps to. Folders are looked up once.
    let mut folders: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut on_disk = |dir: &str| -> String {
        folders
            .entry(paths::key(dir))
            .or_insert_with(|| {
                if Path::new(dir).is_dir() {
                    paths::display(&paths::canonical(Path::new(dir)))
                } else {
                    dir.to_string()
                }
            })
            .clone()
    };
    for e in &mut mirror_entries {
        e.directory = on_disk(&e.directory);
        if paths::is_absolute(&e.file) {
            let file = paths::normalize(&e.file);
            if let Some((dir, name)) = file.rsplit_once('\\')
                && Path::new(&file).is_file()
            {
                let dir = on_disk(dir);
                let name = paths::disk_name(Path::new(&file)).unwrap_or_else(|| name.to_string());
                e.file = format!("{dir}\\{name}");
            }
        }
    }
    (mirror_entries, problems)
}

/// What `sync_profile_db` wrote.
#[derive(Debug, Serialize)]
pub struct ProfileDb {
    /// The folder of the configuration's mirror database (clangd's `--compile-commands-dir`).
    pub dir: String,
    pub entries: usize,
    pub written: bool,
    pub problems: Vec<String>,
}

/// The mirror database of another configuration — one the editor does not read now — written
/// beside the others, for an agent's clangd. The files only this configuration names (generated
/// ones git does not list) and its outside include folders are mirrored too; nothing is removed.
/// What the editor reads (the mirror's `compile_commands.json`, `.clangd`, `repo.json`) stays.
pub fn sync_profile_db(
    ws: &Workspace,
    repo: &RepoPaths,
    db_file: &Path,
    solution: &Path,
    profile: &str,
) -> Result<ProfileDb> {
    if !crate::index::Index::exists(&repo.mirror) {
        bail!("{} has no mirror yet: sync it first", paths::display(&repo.source));
    }
    let entries = db::read(db_file)?;
    let analysis = db::analyze(&entries, &repo.source);
    let (external, _missing) = external_roots(ws, &analysis);
    let read_as = |abs: &Path| ws.override_for(abs).map(|o| o.read_as);
    let repo_root = Root { source: repo.source.clone(), mirror: repo.mirror.clone() };
    let mut problems = Vec::new();
    let mut extra: Vec<String> = analysis.repo_files.iter().cloned().collect();
    extra.extend(ws.extra_under(&repo.source));
    let outcome = mirror::sync_files(&repo_root, &extra, &read_as)?;
    problems.extend(outcome.not_mirrored.iter().map(|(file, problem)| format!("{file}: not mirrored ({problem:?})")));
    for root in &external {
        let files =
            fsx::walk(&root.source, &|_| false).with_context(|| format!("listing {}", paths::display(&root.source)))?;
        mirror::sync(root, files, &read_as)?;
    }
    let mut roots = vec![repo_root];
    roots.extend(external);
    let mapper = Mapper::new(&roots);
    let (rewritten, rewrite_problems) = mirror_entries(&entries, &mapper);
    problems.extend(rewrite_problems);
    let dir = solution_profile_dir(&repo.mirror, solution, profile);
    let violations = db::check(&rewritten, &mapper);
    if !violations.is_empty() {
        problems.extend(violations.into_iter().map(|v| format!("invariant 6: {v}")));
        return Ok(ProfileDb { dir: paths::display(&dir), entries: entries.len(), written: false, problems });
    }
    let text = serde_json::to_string_pretty(&rewritten)? + "\n";
    write_if_changed(&repo.mirror.join(STATE_DIR).join("tmp"), &dir.join("compile_commands.json"), text.as_bytes())?;
    Ok(ProfileDb { dir: paths::display(&dir), entries: entries.len(), written: true, problems })
}

/// Syncs every repository of the workspace (or the one named).
pub fn sync(ws: &Workspace, only: Option<&str>) -> Result<Vec<RepoSync>> {
    let repos: Vec<RepoPaths> =
        ws.repos().into_iter().filter(|r| only.is_none_or(|n| r.name.eq_ignore_ascii_case(n))).collect();
    if repos.is_empty() {
        anyhow::bail!("no repository {} in {}", only.unwrap_or(""), paths::display(&ws.file()));
    }
    repos.iter().map(|r| sync_repo(ws, r).with_context(|| format!("syncing {}", r.name))).collect()
}

#[cfg(test)]
mod tests {
    use super::clangd_text;
    use std::path::Path;

    #[test]
    fn clangd_with_original_and_profile() {
        let text =
            clangd_text(Some("# original\n"), Some(Path::new(r"C:\mirror\.mixenc\db\S-1234\Debug_x64"))).unwrap();
        assert_eq!(
            text,
            "# original\n# >>> mixenc: the configuration lazymsbuild has active (generated; do not edit)\n---\nCompileFlags:\n  CompilationDatabase: C:/mirror/.mixenc/db/S-1234/Debug_x64\n# <<< mixenc\n"
        );
    }

    #[test]
    fn clangd_without_original_but_with_profile() {
        assert!(clangd_text(None, Some(Path::new(r"C:\db"))).unwrap().starts_with("# >>> mixenc:"));
    }

    #[test]
    fn clangd_without_profile_is_the_original() {
        assert_eq!(clangd_text(Some("# original\n"), None).as_deref(), Some("# original\n"));
        assert_eq!(clangd_text(None, None), None);
    }
}
