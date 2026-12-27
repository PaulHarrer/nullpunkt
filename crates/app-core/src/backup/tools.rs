//! Discovery of the external PostgreSQL client tools (`pg_dump`, `pg_restore`,
//! `psql`).
//!
//! Search order: (a) user-configured tools directory, (b) directories on
//! `PATH`, (c) well-known install locations (Windows `Program Files\PostgreSQL\*\bin`,
//! macOS Postgres.app / Homebrew, Linux `/usr/lib/postgresql/*/bin`, `/usr/bin`).
//!
//! The discovery logic is a pure function over candidate directories and an
//! "exists" predicate so it can be unit tested without a real PostgreSQL
//! installation.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub const PG_DUMP: &str = "pg_dump";
pub const PG_RESTORE: &str = "pg_restore";
pub const PSQL: &str = "psql";

/// Platform executable file name for a tool (`pg_dump.exe` on Windows).
pub fn tool_exe_name(tool: &str) -> String {
    format!("{tool}{}", std::env::consts::EXE_SUFFIX)
}

/// Resolved paths for the three PostgreSQL client tools.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredTools {
    pub pg_dump: Option<PathBuf>,
    pub pg_restore: Option<PathBuf>,
    pub psql: Option<PathBuf>,
}

/// Locate a single tool in the given candidate directories, in order.
pub fn discover_tool_in_dirs(
    dirs: &[PathBuf],
    tool: &str,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let name = tool_exe_name(tool);
    dirs.iter()
        .map(|dir| dir.join(&name))
        .find(|path| exists(path))
}

/// Locate all three tools; each tool is resolved independently in directory
/// order.
pub fn discover_tools(dirs: &[PathBuf], exists: &dyn Fn(&Path) -> bool) -> DiscoveredTools {
    DiscoveredTools {
        pg_dump: discover_tool_in_dirs(dirs, PG_DUMP, exists),
        pg_restore: discover_tool_in_dirs(dirs, PG_RESTORE, exists),
        psql: discover_tool_in_dirs(dirs, PSQL, exists),
    }
}

/// Whether `dir` directly contains `tool` as a file.
pub fn tool_in_dir(dir: &Path, tool: &str) -> bool {
    dir.join(tool_exe_name(tool)).is_file()
}

/// Candidate directories in search order (deduplicated, first occurrence wins).
pub fn candidate_dirs(configured: Option<&Path>) -> Vec<PathBuf> {
    let path_var = std::env::var_os("PATH");
    candidate_dirs_from(configured, path_var.as_deref(), well_known_dirs())
}

/// Pure candidate-directory assembly: configured dir, `PATH` entries, then
/// well-known dirs.
pub fn candidate_dirs_from(
    configured: Option<&Path>,
    path_var: Option<&OsStr>,
    well_known: Vec<PathBuf>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = configured {
        dirs.push(dir.to_path_buf());
    }
    if let Some(path_var) = path_var {
        dirs.extend(std::env::split_paths(path_var).filter(|dir| !dir.as_os_str().is_empty()));
    }
    dirs.extend(well_known);

    let mut seen = HashSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

/// Well-known installation directories for the current platform, highest
/// version first for versioned layouts.
pub fn well_known_dirs() -> Vec<PathBuf> {
    if cfg!(windows) {
        let mut dirs = Vec::new();
        let mut found_root = false;
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(key) {
                found_root = true;
                dirs.extend(versioned_bin_dirs(&PathBuf::from(root).join("PostgreSQL")));
            }
        }
        if !found_root {
            for base in [
                r"C:\Program Files\PostgreSQL",
                r"C:\Program Files (x86)\PostgreSQL",
            ] {
                dirs.extend(versioned_bin_dirs(Path::new(base)));
            }
        }
        dirs
    } else if cfg!(target_os = "macos") {
        let mut dirs =
            versioned_bin_dirs(Path::new("/Applications/Postgres.app/Contents/Versions"));
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs
    } else {
        let mut dirs = versioned_bin_dirs(Path::new("/usr/lib/postgresql"));
        dirs.push(PathBuf::from("/usr/bin"));
        dirs
    }
}

/// Numeric leading component of a version-like directory name (`"16"` → 16,
/// `"9.6"` → 9, `"17beta1"` → 17, `"bin"` → `None`).
pub fn numeric_version_prefix(name: &str) -> Option<u64> {
    let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Sort version-like directory paths highest first; unparseable names go last.
pub fn sort_version_dirs(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = dirs;
    dirs.sort_by(|a, b| {
        let va = a
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(numeric_version_prefix);
        let vb = b
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(numeric_version_prefix);
        match (va, vb) {
            (Some(x), Some(y)) => y.cmp(&x).then_with(|| b.cmp(a)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.cmp(a),
        }
    });
    dirs
}

/// Subdirectories of `parent` whose names look like versions, sorted highest
/// first, each with `bin` appended.
pub fn versioned_bin_dirs(parent: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_type()
                .map(|file_type| file_type.is_dir())
                .unwrap_or(false)
        })
        .map(|entry| entry.path())
        .collect();
    sort_version_dirs(dirs)
        .into_iter()
        .map(|dir| dir.join("bin"))
        .collect()
}

/// Extract the version from `<tool> --version` output, e.g.
/// `"pg_dump (PostgreSQL) 16.2"` → `Some("16.2")`.
pub fn parse_tool_version(output: &str) -> Option<String> {
    let first_line = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    if let Some(index) = first_line.find("(PostgreSQL)") {
        let rest = first_line[index + "(PostgreSQL)".len()..].trim();
        if let Some(token) = rest.split_whitespace().next() {
            let cleaned = trim_version_token(token);
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    first_line
        .split_whitespace()
        .rev()
        .find(|token| token.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(trim_version_token)
        .filter(|version| !version.is_empty())
        .map(str::to_string)
}

fn trim_version_token(token: &str) -> &str {
    token.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
}

/// Run `<tool> --version` and parse the reported PostgreSQL version.
pub async fn probe_tool_version(path: &Path) -> Option<String> {
    let mut cmd = tokio::process::Command::new(path);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(super::CREATE_NO_WINDOW);

    let output = cmd.output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_tool_version(&stdout).or_else(|| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        parse_tool_version(&stderr)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn discovers_tools_in_directory_order_with_exists_check() {
        let dir = TempDir::new().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(first.join(tool_exe_name(PSQL)), b"x").unwrap();
        fs::write(second.join(tool_exe_name(PG_DUMP)), b"x").unwrap();
        fs::write(second.join(tool_exe_name(PSQL)), b"x").unwrap();

        let dirs = vec![first.clone(), second.clone()];
        let found = discover_tools(&dirs, &|path: &Path| path.is_file());
        assert_eq!(found.pg_dump, Some(second.join(tool_exe_name(PG_DUMP))));
        assert_eq!(found.pg_restore, None);
        // First directory wins for psql even though second also has it.
        assert_eq!(found.psql, Some(first.join(tool_exe_name(PSQL))));

        // A directory exists but has no matching file.
        let empty = dir.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(discover_tool_in_dirs(&[empty], PG_DUMP, &|p| p.is_file()).is_none());
        assert!(tool_in_dir(&first, PSQL));
        assert!(!tool_in_dir(&first, PG_RESTORE));
    }

    #[test]
    fn candidate_dirs_order_configured_path_well_known_and_dedupe() {
        let path_var = std::env::join_paths([Path::new("p1"), Path::new("p2")]).unwrap();
        let dirs = candidate_dirs_from(
            Some(Path::new("cfg")),
            Some(&path_var),
            vec![PathBuf::from("well"), PathBuf::from("p1")],
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("cfg"),
                PathBuf::from("p1"),
                PathBuf::from("p2"),
                PathBuf::from("well"),
            ]
        );

        // No configured directory: PATH first.
        let dirs = candidate_dirs_from(None, Some(&path_var), vec![PathBuf::from("well")]);
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("p1"),
                PathBuf::from("p2"),
                PathBuf::from("well")
            ]
        );
    }

    #[test]
    fn versioned_dirs_sort_highest_first() {
        let dir = TempDir::new().unwrap();
        let mut paths = Vec::new();
        for name in ["9.6", "16", "17", "bin"] {
            let path = dir.path().join(name);
            fs::create_dir_all(&path).unwrap();
            paths.push(path);
        }
        let sorted = sort_version_dirs(paths);
        let names: Vec<String> = sorted
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["17", "16", "9.6", "bin"]);

        // `versioned_bin_dirs` appends `bin` and ignores non-directories.
        fs::write(dir.path().join("18"), b"not a dir").unwrap();
        let bin_dirs = versioned_bin_dirs(dir.path());
        assert_eq!(bin_dirs[0], dir.path().join("17").join("bin"));
        assert_eq!(bin_dirs[1], dir.path().join("16").join("bin"));
        assert_eq!(
            bin_dirs.last().unwrap(),
            &dir.path().join("bin").join("bin")
        );
    }

    #[test]
    fn parses_tool_version_output() {
        assert_eq!(
            parse_tool_version("pg_dump (PostgreSQL) 16.2\n"),
            Some("16.2".to_string())
        );
        assert_eq!(
            parse_tool_version("psql (PostgreSQL) 16.2 (Ubuntu 16.2-1.pgdg22.04+1)\n"),
            Some("16.2".to_string())
        );
        assert_eq!(
            parse_tool_version("pg_restore (PostgreSQL) 17beta1"),
            Some("17beta1".to_string())
        );
        assert_eq!(parse_tool_version("this has no version"), None);
        assert_eq!(parse_tool_version(""), None);
    }
}
