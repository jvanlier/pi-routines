//! Read a complete candidate deployment from local Git objects, without activation.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    env,
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    str,
};

use anyhow::{Context, Result, bail, ensure};

use crate::definition::{Definition, RoutineId, parse, validate_component};

pub struct Snapshot {
    pub common_dir: PathBuf,
    pub revision: String,
    pub definitions: BTreeMap<RoutineId, Definition>,
}

/// Resolve an explicit checkout and read its local `main` once. The caller owns
/// alias binding and activation; no state changes if validation fails.
pub fn read_committed(alias: &str, checkout: &Path) -> Result<Snapshot> {
    (|| -> Result<Snapshot> {
        validate_component("source alias", alias)?;
        let output = git(
            "-C",
            checkout,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--is-inside-work-tree",
                "--show-prefix",
                "--git-common-dir",
            ],
        )?;
        let common_dir = output
            .strip_prefix(b"true\n\n")
            .and_then(|path| path.strip_suffix(b"\n"))
            .context("expected the root of a Git working tree")?;
        let common_dir = Path::new(OsStr::from_bytes(common_dir))
            .canonicalize()
            .context("resolve canonical Git common directory")?;
        // Check the full refname and empty symref column: no prefix match, DWIM
        // fallback to another namespace or indirection to another branch.
        let output = git(
            "--git-dir",
            &common_dir,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(symref)%00%(objectname)",
                "refs/heads/main",
            ],
        )
        .context("pin local refs/heads/main")?;
        let revision = str::from_utf8(&output)?
            .strip_prefix("refs/heads/main\0\0")
            .and_then(|line| line.strip_suffix('\n'))
            .filter(|oid| is_oid(oid))
            .context("cannot pin local refs/heads/main: expected a direct commit ref")?;
        let definitions = read_tree(alias, &common_dir, revision)
            .with_context(|| format!("revision {revision}"))?;
        Ok(Snapshot {
            common_dir,
            revision: revision.into(),
            definitions,
        })
    })()
    .with_context(|| format!("source {alias:?} at {:?}", checkout))
}

fn read_tree(
    alias: &str,
    common_dir: &Path,
    revision: &str,
) -> Result<BTreeMap<RoutineId, Definition>> {
    let run = |args: &[&str]| git("--git-dir", common_dir, args);
    ensure!(
        run(&["cat-file", "-t", revision])? == b"commit\n",
        "local main must point to a commit"
    );
    let root = run(&["ls-tree", "--full-tree", "-z", revision, "--", "routines"])?;
    let oid = (|| {
        let mut entries = records(&root);
        let (mode, kind, oid, path) = parse_record(entries.next().context("missing directory")?)?;
        ensure!(
            mode == "040000" && kind == "tree" && path == b"routines",
            "expected a committed directory, not a symlink or other entry"
        );
        ensure!(entries.next().is_none(), "duplicate directory entries");
        Ok::<_, anyhow::Error>(oid)
    })()
    .context("routines/")?;
    let tree = run(&["ls-tree", "--full-tree", "-z", oid]).context("routines/")?;
    let mut definitions = BTreeMap::new();
    for record in records(&tree) {
        let (mode, kind, oid, name) = parse_record(record).context("routines/")?;
        let Some(stem) = name.strip_suffix(b".md") else {
            continue;
        };
        (|| {
            ensure!(
                matches!(mode, "100644" | "100755") && kind == "blob",
                "expected a regular Markdown blob, not a symlink or other entry"
            );
            let id = RoutineId::new(
                alias,
                str::from_utf8(stem).context("expected a UTF-8 filename stem")?,
            )?;
            match definitions.entry(id) {
                Entry::Occupied(entry) => bail!("duplicate routine ID {}", entry.key()),
                Entry::Vacant(entry) => {
                    entry.insert(parse(&run(&["cat-file", "blob", oid])?)?);
                }
            }
            Ok(())
        })()
        .with_context(|| format!("routines/{}", String::from_utf8_lossy(name).escape_debug()))?;
    }
    Ok(definitions)
}

fn records(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|&byte| byte == 0)
        .filter(|record| !record.is_empty())
}

fn parse_record(record: &[u8]) -> Result<(&str, &str, &str, &[u8])> {
    let tab = record
        .iter()
        .position(|&b| b == b'\t')
        .context("malformed Git tree entry")?;
    let mut header = str::from_utf8(&record[..tab])?.split(' ');
    match (header.next(), header.next(), header.next(), header.next()) {
        (Some(mode), Some(kind), Some(oid), None) if is_oid(oid) => {
            Ok((mode, kind, oid, &record[tab + 1..]))
        }
        _ => bail!("malformed Git tree entry"),
    }
}

fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn git(location_flag: &str, location: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .env_clear()
        .env(
            "PATH",
            env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["--no-replace-objects", location_flag])
        .arg(location)
        .args(args)
        .output()
        .with_context(|| format!("run git {}", args[0]))?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    Ok(output.stdout)
}
