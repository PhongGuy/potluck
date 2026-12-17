//! The git plumbing the hook runs inside the push's quarantine.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};

/// A hex object name: 40 (SHA-1) or 64 (SHA-256) lower-case hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Sha(String);

impl Sha {
    /// Parses an object name of either width, folding upper-case hex to lower; anything else
    /// is [`ParseError::NotHex`].
    pub fn parse(hex: &str) -> Result<Sha, ParseError> {
        let width_ok = hex.len() == 40 || hex.len() == 64;
        if !width_ok || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ParseError::NotHex {
                text: hex.to_owned(),
            });
        }
        Ok(Sha(hex.to_ascii_lowercase()))
    }

    /// [`Sha::parse`] on a raw field; a field that is not UTF-8 is [`ParseError::NotHex`].
    fn parse_bytes(field: &[u8]) -> Result<Sha, ParseError> {
        let text = std::str::from_utf8(field).map_err(|_| ParseError::NotHex {
            text: String::from_utf8_lossy(field).into_owned(),
        })?;
        Sha::parse(text)
    }

    /// The lower-case hex digits.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Every digit is `0`: git's "no object".
    pub fn is_zero(&self) -> bool {
        self.0.bytes().all(|b| b == b'0')
    }
}

impl fmt::Display for Sha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One `<old> <new> <ref>` line of pre-receive stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RefUpdate {
    old: Sha,
    new: Sha,
    name: Vec<u8>,
}

impl RefUpdate {
    /// Parses exactly three space-separated fields; a trailing newline is fine. The ref name
    /// keeps its exact bytes, while the object names must be UTF-8 hex.
    pub fn parse_line(line: &[u8]) -> Result<RefUpdate, ParseError> {
        let shape = || ParseError::Shape {
            line: String::from_utf8_lossy(line).into_owned(),
        };
        let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
        let fields: Vec<&[u8]> = trimmed.split(|&b| b == b' ').collect();
        let [old, new, name] = fields.as_slice() else {
            return Err(shape());
        };
        if name.is_empty() {
            return Err(shape());
        }
        Ok(RefUpdate {
            old: Sha::parse_bytes(old)?,
            new: Sha::parse_bytes(new)?,
            name: name.to_vec(),
        })
    }

    /// The ref's value before the push.
    pub fn old(&self) -> &Sha {
        &self.old
    }

    /// The ref's value the push proposes.
    // An accessor named after git's own `<old> <new> <ref>` field, not a constructor.
    #[allow(clippy::new_ret_no_self, clippy::wrong_self_convention)]
    pub fn new(&self) -> &Sha {
        &self.new
    }

    /// The full ref name as git sent it, such as `refs/heads/main`; not always UTF-8.
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    /// `new` is all zeros: the ref is being deleted and there is nothing to scan.
    pub fn is_delete(&self) -> bool {
        self.new.is_zero()
    }
}

/// Why a stdin line was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ParseError {
    /// Not 40 or 64 hex digits.
    #[error("not an object name: {text:?}")]
    NotHex {
        /// The offending field.
        text: String,
    },
    /// Not three fields.
    #[error("expected `<old> <new> <ref>`: {line:?}")]
    Shape {
        /// The whole line.
        line: String,
    },
}

/// What a pushed ref points at once tags are peeled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ObjectType {
    /// A commit: the spec's path.
    Commit,
    /// A bare tree: scanned whole.
    Tree,
    /// A bare blob: one entry at path `/`.
    Blob,
}

/// A blob at a path, as a new commit adds or changes it, or as a tree holds it. The path is
/// bytes: git paths need not be UTF-8, and two distinct paths must never merge.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Entry {
    path: Vec<u8>,
    sha: Sha,
}

impl Entry {
    /// The blob `sha` at `path`.
    pub fn new(path: Vec<u8>, sha: Sha) -> Entry {
        Entry { path, sha }
    }

    /// The path's raw bytes.
    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The path for rules and display: `String::from_utf8_lossy`.
    pub fn path_lossy(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }

    /// The blob's name.
    pub fn sha(&self) -> &Sha {
        &self.sha
    }
}

/// A path whose blob differs between two tips, with the blob on each side. A side is `None`
/// when the path is absent there or is a gitlink.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TipEntry {
    path: Vec<u8>,
    old: Option<Sha>,
    new: Option<Sha>,
}

impl TipEntry {
    /// The path's raw bytes.
    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The path for rules and display: `String::from_utf8_lossy`.
    pub fn path_lossy(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }

    /// The blob at the old tip; `None` when absent there or a gitlink.
    pub fn old(&self) -> Option<&Sha> {
        self.old.as_ref()
    }

    /// The blob at the new tip; `None` when absent there or a gitlink.
    // An accessor paired with `old`, not a constructor.
    #[allow(clippy::new_ret_no_self, clippy::wrong_self_convention)]
    pub fn new(&self) -> Option<&Sha> {
        self.new.as_ref()
    }
}

/// Runs git against one repository. The child inherits this process's environment, so git's
/// quarantine variables reach it; `git_dir`, when set, is passed as `GIT_DIR`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Git {
    binary: PathBuf,
    git_dir: Option<PathBuf>,
    max_runtime: Option<Duration>,
}

/// What a git child's stderr is kept up to; the rest is read and dropped.
const STDERR_KEEP: u64 = 4096;

impl Git {
    /// `POTLUCK_GIT` (default `git`); the repository is whatever `GIT_DIR` and the cwd say.
    pub fn from_env() -> Git {
        let binary = std::env::var_os("POTLUCK_GIT").unwrap_or_else(|| OsString::from("git"));
        Git::new(PathBuf::from(binary), None)
    }

    /// A runner for `binary`, with `git_dir` passed as `GIT_DIR` when set.
    pub fn new(binary: PathBuf, git_dir: Option<PathBuf>) -> Git {
        Git {
            binary,
            git_dir,
            max_runtime: None,
        }
    }

    /// The same runner, with every git child and its process group SIGKILLed once `limit` has
    /// passed since it started; the killed call fails. Unset, a child runs as long as it likes.
    #[must_use]
    pub fn with_max_runtime(mut self, limit: Duration) -> Git {
        self.max_runtime = Some(limit);
        self
    }

    /// `cat-file --batch-check` on `<sha>^{}`: the peeled object and its type. A missing
    /// object or a type other than commit, tree or blob is `GitCmdError::Output`.
    pub fn peel(&self, sha: &Sha) -> Result<(Sha, ObjectType), GitCmdError> {
        let out = self.run(
            "cat-file",
            &[OsStr::new("--batch-check")],
            Some(format!("{sha}^{{}}\n").into_bytes()),
        )?;
        let text = String::from_utf8_lossy(&out);
        peel_line(text.lines().next().unwrap_or_default())
    }

    /// `cat-file --batch-check` once over `<sha>^{}` for every name, in order: for each name
    /// exactly what `peel` returns for it, a per-name failure included. A spawn or exit failure,
    /// or a reply count other than the input count, fails the whole call. Empty input runs no git.
    pub fn peel_each(&self, shas: &[Sha]) -> Result<Vec<PeelAnswer>, GitCmdError> {
        if shas.is_empty() {
            return Ok(Vec::new());
        }
        let lines = self.peel_lines(shas, None)?;
        Ok(lines.iter().map(|line| peel_line(line)).collect())
    }

    /// One `cat-file --batch-check` over `<sha>^{}` for every name, then `<rev>^{commit}`: the
    /// peels exactly as `peel_each` answers them, and the commit `rev` names: `Some` for a
    /// commit, `None` for a `missing` reply (absent, dangling, or not peeling to a commit). Any
    /// other reply line is `GitCmdError::Output` in that slot alone; a `rev` with a space or
    /// newline is not asked and answers `GitCmdError::Output`. A spawn or exit failure, or a
    /// reply count other than the lines asked, fails the whole call. Always runs git.
    pub fn peel_each_and_commit(
        &self,
        shas: &[Sha],
        rev: &str,
    ) -> Result<(Vec<PeelAnswer>, CommitAnswer), GitCmdError> {
        // The whole input line is the name, so a space or newline would ask something else.
        let askable = !rev.contains([' ', '\n']);
        let mut lines = self.peel_lines(shas, askable.then_some(rev))?;
        let commit = match askable.then(|| lines.pop()).flatten() {
            Some(line) => commit_line(&line),
            None => Err(GitCmdError::Output {
                subcommand: "cat-file",
                detail: format!("a revision with a space or newline: {rev:?}"),
            }),
        };
        Ok((lines.iter().map(|line| peel_line(line)).collect(), commit))
    }

    /// Runs `cat-file --batch-check` over `<sha>^{}` for every name, then `<rev>^{commit}` when
    /// given, and returns one reply line per line asked; any other reply count fails closed.
    fn peel_lines(&self, shas: &[Sha], rev: Option<&str>) -> Result<Vec<String>, GitCmdError> {
        const SUB: &str = "cat-file";
        let mut input = Vec::with_capacity(shas.len() * 68);
        for sha in shas {
            input.extend_from_slice(sha.as_str().as_bytes());
            input.extend_from_slice(b"^{}\n");
        }
        if let Some(rev) = rev {
            input.extend_from_slice(format!("{rev}^{{commit}}\n").as_bytes());
        }
        let asked = shas.len() + usize::from(rev.is_some());
        let out = self.run(SUB, &[OsStr::new("--batch-check")], Some(input))?;
        let text = String::from_utf8_lossy(&out);
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        // Replies pair with names by position, so a lost or extra line fails every name.
        if lines.len() != asked {
            return Err(GitCmdError::Output {
                subcommand: SUB,
                detail: format!("{} replies for {asked} names", lines.len()),
            });
        }
        Ok(lines)
    }

    /// `merge-base --is-ancestor <old> <new>`: whether `old` is reachable from `new`. git
    /// answers by exit code, 0 yes and 1 no; any other exit, a signal or the run limit is
    /// `GitCmdError::Failed`, so a broken check never reads as "not an ancestor".
    pub fn is_ancestor(&self, old: &Sha, new: &Sha) -> Result<bool, GitCmdError> {
        const SUB: &str = "merge-base";
        let args = [
            OsStr::new("--is-ancestor"),
            OsStr::new(old.as_str()),
            OsStr::new(new.as_str()),
        ];
        self.yes_or_no(SUB, &args)
    }

    /// `show-ref --verify --quiet <name>`: whether the full ref `name` exists. Answered by exit
    /// code like `is_ancestor`, so a broken lookup is `GitCmdError::Failed`, never "absent".
    pub fn ref_exists(&self, name: &[u8]) -> Result<bool, GitCmdError> {
        use std::os::unix::ffi::OsStrExt;
        let args = [
            OsStr::new("--verify"),
            OsStr::new("--quiet"),
            OsStr::from_bytes(name),
        ];
        self.yes_or_no("show-ref", &args)
    }

    /// `rev-parse --verify --quiet refs/heads/<branch>^{commit}`: the commit the branch names, or
    /// `None` when the branch is absent, dangling or does not peel to a commit (git exit 1). Any
    /// other exit, a signal, the run limit or output that is not one object name is an error.
    pub fn branch_tip(&self, branch: &str) -> Result<Option<Sha>, GitCmdError> {
        const SUB: &str = "rev-parse";
        let name = format!("refs/heads/{branch}^{{commit}}");
        let args = [
            OsStr::new("--verify"),
            OsStr::new("--quiet"),
            OsStr::new(&name),
        ];
        // Answered by exit code like `yes_or_no`, but the commit name on stdout is kept.
        let mut running = self.spawn(SUB, &args, None)?;
        let mut out = Vec::new();
        let read = match running.child.stdout.take() {
            Some(mut stdout) => stdout.read_to_end(&mut out).map(|_| ()),
            None => Ok(()),
        };
        if let Err(source) = read {
            running.abort();
            return Err(GitCmdError::Spawn {
                subcommand: SUB,
                source,
            });
        }
        let (status, stderr) = running.exit()?;
        match status.code() {
            Some(0) => {
                let line = out.strip_suffix(b"\n").unwrap_or(&out);
                Sha::parse_bytes(line)
                    .map(Some)
                    .map_err(|_| GitCmdError::Output {
                        subcommand: SUB,
                        detail: format!("{:?}", String::from_utf8_lossy(&out)),
                    })
            }
            Some(1) => Ok(None),
            _ => Err(failed(SUB, &stderr)),
        }
    }

    /// Runs a git that answers by exit code: 0 is yes, 1 is no, and any other exit, a signal or
    /// the run limit is `GitCmdError::Failed`. stdout is drained and dropped.
    fn yes_or_no(&self, subcommand: &'static str, args: &[&OsStr]) -> Result<bool, GitCmdError> {
        let mut running = self.spawn(subcommand, args, None)?;
        let read = match running.child.stdout.take() {
            Some(mut stdout) => std::io::copy(&mut stdout, &mut std::io::sink()).map(|_| ()),
            None => Ok(()),
        };
        if let Err(source) = read {
            running.abort();
            return Err(GitCmdError::Spawn { subcommand, source });
        }
        let (status, stderr) = running.exit()?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failed(subcommand, &stderr)),
        }
    }

    /// `rev-list --stdin --not --all` fed `<tip>` and `^<exclude>..`: commits new to the
    /// repository.
    pub fn new_commits(&self, tip: &Sha, exclude: &[Sha]) -> Result<Vec<Sha>, GitCmdError> {
        self.rev_list(&[], tip, exclude)
    }

    /// `rev-list --objects --stdin --not --all` fed `<tip>` and `^<exclude>..`: every new
    /// object's name.
    pub fn new_objects(&self, tip: &Sha, exclude: &[Sha]) -> Result<HashSet<Sha>, GitCmdError> {
        Ok(self
            .rev_list(&["--objects"], tip, exclude)?
            .into_iter()
            .collect())
    }

    /// `rev-list --objects --filter=object:type=tag --filter-provided-objects --stdin --not
    /// --all` fed `<tip>` and `^<exclude>..`: every annotated tag new to the repository from
    /// `tip` down to its target, `tip` itself included when it is one; empty when `tip` is a
    /// commit, tree or blob.
    pub fn new_tags(&self, tip: &Sha, exclude: &[Sha]) -> Result<Vec<Sha>, GitCmdError> {
        self.rev_list(
            &[
                "--objects",
                "--filter=object:type=tag",
                "--filter-provided-objects",
            ],
            tip,
            exclude,
        )
    }

    /// `rev-list --objects --filter=object:type=tag --filter-provided-objects --stdin --not
    /// --all` with `tips` on stdin: every annotated tag new to the repository reachable from any
    /// tip through tag chains, tips included. Empty input runs no git.
    pub fn new_tag_set(&self, tips: &[Sha]) -> Result<HashSet<Sha>, GitCmdError> {
        const SUB: &str = "rev-list";
        if tips.is_empty() {
            return Ok(HashSet::new());
        }
        // Names read from stdin stay positive; only `--all` is negated.
        let args = [
            "--objects",
            "--filter=object:type=tag",
            "--filter-provided-objects",
            "--stdin",
            "--not",
            "--all",
        ]
        .map(OsStr::new);
        let out = self.run(SUB, &args, Some(name_lines(tips)))?;
        Ok(first_tokens(SUB, &out)?.into_iter().collect())
    }

    /// `rev-list --stdin --not --all` with `commits` on stdin: every commit reachable from one
    /// of them that no ref reaches, the named ones included when no ref reaches them. Empty input
    /// runs no git.
    pub fn new_commit_set(&self, commits: &[Sha]) -> Result<HashSet<Sha>, GitCmdError> {
        const SUB: &str = "rev-list";
        if commits.is_empty() {
            return Ok(HashSet::new());
        }
        // Names read from stdin stay positive; only `--all` is negated.
        let args = ["--stdin", "--not", "--all"].map(OsStr::new);
        let out = self.run(SUB, &args, Some(name_lines(commits)))?;
        Ok(first_tokens(SUB, &out)?.into_iter().collect())
    }

    /// `cat-file --batch` once over `tags`: each tag's `object` header. Reads any tag size but
    /// holds at most its header line, never an over-cap message. A missing name, a non-tag or a
    /// tag whose first header is not `object <sha>` is `GitCmdError::Output`. Empty input runs
    /// no git.
    pub fn tag_targets(&self, tags: &[Sha]) -> Result<HashMap<Sha, Sha>, GitCmdError> {
        let mut targets = HashMap::with_capacity(tags.len());
        self.batch_stream(tags, |reader, tag| {
            let Some(target) = read_tag_target(reader, tag)? else {
                return Ok(false);
            };
            targets.insert(tag.clone(), target);
            Ok(true)
        })?;
        Ok(targets)
    }

    /// `diff-tree -r -c --root -z --stdin` over `commits`: each path a commit's result adds or
    /// changes against every one of its parents (a plain commit's diff, a root commit's whole
    /// tree), so a clean merge yields nothing; deletions and mode-160000 entries left out;
    /// deduplicated by (path, sha) in first-seen order. Empty input yields empty output without
    /// running git. Any number of commits.
    pub fn changed_entries(&self, commits: &[Sha]) -> Result<Vec<Entry>, GitCmdError> {
        const SUB: &str = "diff-tree";
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        let out = self.run(SUB, &DIFF_STDIN.map(OsStr::new), Some(name_lines(commits)))?;
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        diff_records(&out, |record| {
            if let DiffRecord::Entry(entry) = record
                && seen.insert(entry.clone())
            {
                entries.push(entry);
            }
            Ok(())
        })?;
        Ok(entries)
    }

    /// `diff-tree -r -c --root -z --stdin` once over every list's commits: per list, exactly what
    /// `changed_entries` returns for that list alone. A commit is fed once and its entries go to
    /// the first list naming it; a header naming no fed commit is `GitCmdError::Output`. All lists
    /// empty runs no git.
    pub fn changed_entries_each(&self, lists: &[Vec<Sha>]) -> Result<Vec<Vec<Entry>>, GitCmdError> {
        const SUB: &str = "diff-tree";
        let mut owner: HashMap<&Sha, usize> = HashMap::new();
        let mut fed = Vec::new();
        for (li, list) in lists.iter().enumerate() {
            for commit in list {
                owner.entry(commit).or_insert_with(|| {
                    fed.push(commit.clone());
                    li
                });
            }
        }
        let mut each: Vec<Vec<Entry>> = vec![Vec::new(); lists.len()];
        if fed.is_empty() {
            return Ok(each);
        }
        let out = self.run(SUB, &DIFF_STDIN.map(OsStr::new), Some(name_lines(&fed)))?;
        // Each header routes the entries after it to its commit's list; an entry with no
        // header before it, or a header git was not fed, fails closed.
        let mut seen: Vec<HashSet<Entry>> = vec![HashSet::new(); lists.len()];
        let mut current: Option<usize> = None;
        diff_records(&out, |record| {
            let stray = |detail: String| GitCmdError::Output {
                subcommand: SUB,
                detail,
            };
            match record {
                DiffRecord::Commit(commit) => {
                    let li = owner
                        .get(&commit)
                        .ok_or_else(|| stray(format!("{:?}", commit.as_str())))?;
                    current = Some(*li);
                }
                DiffRecord::Entry(entry) => {
                    let li = current.ok_or_else(|| stray(entry.path_lossy()))?;
                    if seen[li].insert(entry.clone()) {
                        each[li].push(entry);
                    }
                }
            }
            Ok(())
        })?;
        Ok(each)
    }

    /// `diff-tree -r -z <old> <new>`: every path whose blob differs between the two trees,
    /// statuses `A`, `M`, `T` and `D`, with each side's blob or `None`.
    pub fn tip_diff(&self, old: &Sha, new: &Sha) -> Result<Vec<TipEntry>, GitCmdError> {
        let args = ["-r", "-z", old.as_str(), new.as_str()].map(OsStr::new);
        let out = self.run("diff-tree", &args, None)?;
        let mut entries = Vec::new();
        tip_records(&out, |record| match record {
            TipRecord::Tip(sha) => Err(GitCmdError::Output {
                subcommand: "diff-tree",
                detail: format!("{:?}", sha.as_str()),
            }),
            TipRecord::Entry(entry) => {
                entries.push(entry);
                Ok(())
            }
        })?;
        Ok(entries)
    }

    /// `diff-tree -r -z --stdin` fed `<tip> <base>` once per distinct tip: per input tip, in
    /// order, exactly what `tip_diff(base, tip)` returns; a repeated tip gets the same list, a tip
    /// with no difference an empty one. A header naming no fed tip, or an entry before any
    /// header, is `GitCmdError::Output`. Empty `tips` runs no git.
    pub fn tip_diffs(&self, base: &Sha, tips: &[Sha]) -> Result<Vec<Vec<TipEntry>>, GitCmdError> {
        const SUB: &str = "diff-tree";
        if tips.is_empty() {
            return Ok(Vec::new());
        }
        let mut slot: HashMap<&Sha, usize> = HashMap::new();
        let mut input = Vec::new();
        for tip in tips {
            let next = slot.len();
            slot.entry(tip).or_insert_with(|| {
                input.extend_from_slice(format!("{tip} {base}\n").as_bytes());
                next
            });
        }
        let out = self.run(SUB, &["-r", "-z", "--stdin"].map(OsStr::new), Some(input))?;
        // Each header routes the entries after it to its tip; an entry with no header before
        // it, or a header git was not fed, fails closed.
        let mut lists: Vec<Vec<TipEntry>> = vec![Vec::new(); slot.len()];
        let mut current: Option<usize> = None;
        tip_records(&out, |record| {
            let stray = |detail: String| GitCmdError::Output {
                subcommand: SUB,
                detail,
            };
            match record {
                TipRecord::Tip(sha) => {
                    let si = slot
                        .get(&sha)
                        .ok_or_else(|| stray(format!("{:?}", sha.as_str())))?;
                    current = Some(*si);
                }
                TipRecord::Entry(entry) => {
                    let si = current.ok_or_else(|| stray(entry.path_lossy()))?;
                    lists[si].push(entry);
                }
            }
            Ok(())
        })?;
        Ok(tips.iter().map(|tip| lists[slot[tip]].clone()).collect())
    }

    /// `cat-file --batch-check` on `<rev>:<path>`: the blob there, `None` when the path is
    /// absent or names something other than a blob. A path with a newline cannot be asked.
    pub fn blob_at(&self, rev: &Sha, path: &str) -> Result<Option<Sha>, GitCmdError> {
        let input = rev_path_line(rev, path)?;
        let out = self.run("cat-file", &[OsStr::new("--batch-check")], Some(input))?;
        let line = out.split(|&b| b == b'\n').next().unwrap_or_default();
        Ok(blob_reply(line)?.map(|(sha, _)| sha))
    }

    /// `cat-file --batch-check` once over `<rev>:<path>` for every rev: per rev the blob there and
    /// its size, `None` when the path is absent or names a non-blob. A path with a newline is
    /// `GitCmdError::Output` before any git runs; a reply count other than the input count, or an
    /// unreadable line, is `GitCmdError::Output`. Empty input runs no git.
    pub fn blobs_at(
        &self,
        revs: &[Sha],
        path: &str,
    ) -> Result<Vec<Option<(Sha, u64)>>, GitCmdError> {
        const SUB: &str = "cat-file";
        let mut input = Vec::new();
        for rev in revs {
            input.extend_from_slice(&rev_path_line(rev, path)?);
        }
        if revs.is_empty() {
            return Ok(Vec::new());
        }
        let out = self.run(SUB, &[OsStr::new("--batch-check")], Some(input))?;
        let body = out.strip_suffix(b"\n").unwrap_or(&out);
        let lines: Vec<&[u8]> = if body.is_empty() {
            Vec::new()
        } else {
            body.split(|&b| b == b'\n').collect()
        };
        // Replies pair with revs by position, so a lost or extra line fails every rev.
        if lines.len() != revs.len() {
            return Err(GitCmdError::Output {
                subcommand: SUB,
                detail: format!("{} replies for {} names", lines.len(), revs.len()),
            });
        }
        lines.into_iter().map(blob_reply).collect()
    }

    /// `ls-tree -r -z <rev>`: every blob in the tree (mode 160000 left out); `rev` may be a
    /// commit, a tree or a tag of either.
    pub fn tree_entries(&self, rev: &Sha) -> Result<Vec<Entry>, GitCmdError> {
        const SUB: &str = "ls-tree";
        let args = [OsStr::new("-r"), OsStr::new("-z"), OsStr::new(rev.as_str())];
        let out = self.run(SUB, &args, None)?;
        let mut entries = Vec::new();
        for record in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let unexpected = || GitCmdError::Output {
                subcommand: SUB,
                detail: format!("{:?}", String::from_utf8_lossy(record)),
            };
            // `<mode> <type> <sha>\t<path>`: the path is everything after the first tab.
            let tab = record
                .iter()
                .position(|&b| b == b'\t')
                .ok_or_else(unexpected)?;
            let (meta, path) = (&record[..tab], &record[tab + 1..]);
            let fields: Vec<&[u8]> = meta.split(|&b| b == b' ').collect();
            let [_mode, kind, sha] = fields[..] else {
                return Err(unexpected());
            };
            if kind == b"blob" {
                entries.push(Entry::new(
                    path.to_vec(),
                    parse_sha(sha).ok_or_else(unexpected)?,
                ));
            }
        }
        Ok(entries)
    }

    /// `cat-file --batch-check` over `shas`: sizes of the names that are blobs; other types
    /// and missing names are left out. Any number of names.
    pub fn blob_sizes(&self, shas: &[Sha]) -> Result<HashMap<Sha, u64>, GitCmdError> {
        const SUB: &str = "cat-file";
        if shas.is_empty() {
            return Ok(HashMap::new());
        }
        let out = self.run(SUB, &[OsStr::new("--batch-check")], Some(name_lines(shas)))?;
        let mut sizes = HashMap::new();
        for line in out.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            match parse_header(line) {
                Some(Header::Found { sha, kind, size }) => {
                    if kind == b"blob" {
                        sizes.insert(sha, size);
                    }
                }
                Some(Header::Missing { .. }) => {}
                None => {
                    return Err(GitCmdError::Output {
                        subcommand: SUB,
                        detail: format!("{:?}", String::from_utf8_lossy(line)),
                    });
                }
            }
        }
        Ok(sizes)
    }

    /// `cat-file --batch` over `shas`, calling `f(sha, bytes)` once per blob in the order
    /// given as the stream arrives; non-blobs and missing names are skipped. One blob is in
    /// memory at a time, and callers pass only names at or under
    /// [`MAX_CONTENT_BYTES`](crate::kinds::generic::MAX_CONTENT_BYTES): content scanning is
    /// capped there to bound the hook's cost per push, so a larger blob gets path rules only and
    /// is never read. A reply for another name, a larger blob or an unreadable reply is
    /// `GitCmdError::Output`, with none of git's output in it.
    pub fn for_each_blob(
        &self,
        shas: &[Sha],
        f: impl FnMut(&Sha, &[u8]),
    ) -> Result<(), GitCmdError> {
        self.for_each_object(shas, Keep::Blobs, f)
    }

    /// `cat-file --batch` over `shas`, calling `f(sha, message)` once per commit or tag object
    /// in the order given: `message` is everything after the object's header block (the first
    /// blank line), empty when the object has none. Blobs, trees, missing names and objects
    /// whose size as `cat-file` reports it exceeds
    /// [`MAX_CONTENT_BYTES`](crate::kinds::generic::MAX_CONTENT_BYTES) are read past and
    /// skipped: content scanning is capped there to bound the hook's cost per push, so an
    /// over-cap message is deliberately left unscanned. A reply for another name or an
    /// unreadable reply is `GitCmdError::Output`, with none of git's output in it. Empty input
    /// yields no call and runs no git.
    pub fn for_each_message(
        &self,
        shas: &[Sha],
        mut f: impl FnMut(&Sha, &[u8]),
    ) -> Result<(), GitCmdError> {
        self.for_each_object(shas, Keep::Messages, |sha, body| {
            let message = body
                .windows(2)
                .position(|w| w == b"\n\n")
                .map_or(&[][..], |at| &body[at + 2..]);
            f(sha, message);
        })
    }

    /// The shared `cat-file --batch` stream: `f` sees each object `keep` admits, in order.
    fn for_each_object(
        &self,
        shas: &[Sha],
        keep: Keep,
        mut f: impl FnMut(&Sha, &[u8]),
    ) -> Result<(), GitCmdError> {
        let mut header = Vec::new();
        let mut body = Vec::new();
        // One reply per name, in order: a header, then for a found object exactly `size`
        // bytes and a newline. A body `keep` does not admit is read into the sink, never kept.
        self.batch_stream(shas, |reader, sha| {
            header.clear();
            match read_reply(reader, sha, keep, &mut header, &mut body)? {
                Reply::Kept => f(sha, &body),
                Reply::Skipped => {}
                Reply::Eof => return Ok(false),
            }
            Ok(true)
        })
    }

    /// Runs `cat-file --batch` over `shas` and calls `read` once per name, in order, to consume
    /// that name's reply; `read` answers `false` when stdout ended before the reply. An early end
    /// or a `read` error stops git and fails the call. Empty input runs no git.
    fn batch_stream(
        &self,
        shas: &[Sha],
        mut read: impl FnMut(
            &mut BufReader<std::process::ChildStdout>,
            &Sha,
        ) -> Result<bool, GitCmdError>,
    ) -> Result<(), GitCmdError> {
        const SUB: &str = "cat-file";
        if shas.is_empty() {
            return Ok(());
        }
        let mut running = self.spawn(SUB, &[OsStr::new("--batch")], Some(name_lines(shas)))?;
        let Some(stdout) = running.child.stdout.take() else {
            running.abort();
            return Err(GitCmdError::Output {
                subcommand: SUB,
                detail: "no stdout".to_owned(),
            });
        };
        let mut reader = BufReader::new(stdout);
        for sha in shas {
            match read(&mut reader, sha) {
                Ok(true) => {}
                Ok(false) => {
                    drop(reader);
                    // git quitting early usually means it failed; prefer its own reason.
                    running.finish()?;
                    return Err(GitCmdError::Output {
                        subcommand: SUB,
                        detail: "output ended early".to_owned(),
                    });
                }
                Err(err) => {
                    // Close stdout first: a wrapper's grandchild blocked writing to it would
                    // otherwise keep stderr open past the kill and hang the drain.
                    drop(reader);
                    running.abort();
                    return Err(err);
                }
            }
        }
        drop(reader);
        running.finish()
    }

    /// `rev-list <flags> --stdin --not --all` fed `<tip>` and `^<exclude>..`, keeping the first
    /// token of each line: with `--objects` a line may carry a path after the name, in any
    /// bytes.
    fn rev_list(
        &self,
        flags: &[&str],
        tip: &Sha,
        exclude: &[Sha],
    ) -> Result<Vec<Sha>, GitCmdError> {
        const SUB: &str = "rev-list";
        let mut args: Vec<&OsStr> = flags.iter().map(OsStr::new).collect();
        args.extend(["--stdin", "--not", "--all"].map(OsStr::new));
        // Names go on stdin so no exclusion list can pass ARG_MAX; stdin names ignore the
        // command line's `--not`, so each exclusion carries its own `^`.
        let mut input = Vec::with_capacity((exclude.len() + 1) * 66);
        input.extend_from_slice(tip.as_str().as_bytes());
        input.push(b'\n');
        for sha in exclude {
            input.push(b'^');
            input.extend_from_slice(sha.as_str().as_bytes());
            input.push(b'\n');
        }
        let out = self.run(SUB, &args, Some(input))?;
        first_tokens(SUB, &out)
    }

    /// Starts `git <args>` with stdin, stdout and stderr piped, feeding `input` from its own
    /// thread and draining stderr on another (capped at STDERR_KEEP): git blocks once a pipe
    /// holds 64 KiB, so writing everything first and reading after deadlocks on large inputs or
    /// outputs. With a run limit the child leads its own process group and a watchdog kills
    /// that group once the limit passes. The caller reads stdout, then calls `finish`.
    fn spawn(
        &self,
        subcommand: &'static str,
        args: &[&OsStr],
        input: Option<Vec<u8>>,
    ) -> Result<Running, GitCmdError> {
        let mut cmd = Command::new(&self.binary);
        // A replace ref would have git hand back another object than the one named.
        cmd.env("GIT_NO_REPLACE_OBJECTS", "1");
        if let Some(dir) = &self.git_dir {
            cmd.env("GIT_DIR", dir);
        }
        if self.max_runtime.is_some() {
            cmd.process_group(0);
        }
        cmd.arg(subcommand)
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|source| GitCmdError::Spawn { subcommand, source })?;
        let watchdog = self
            .max_runtime
            .and_then(|limit| Watchdog::start(&child, limit));
        let writer = input.and_then(|bytes| {
            let mut stdin = child.stdin.take()?;
            // EPIPE here means git quit early; its exit status says why.
            Some(std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            }))
        });
        let stderr = child.stderr.take();
        let drain = std::thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut err) = stderr {
                let _ = (&mut err).take(STDERR_KEEP).read_to_end(&mut kept);
                let _ = std::io::copy(&mut err, &mut std::io::sink());
            }
            kept
        });
        Ok(Running {
            subcommand,
            child,
            writer,
            drain,
            watchdog,
        })
    }

    /// `spawn`, read stdout to EOF, `finish`; returns stdout.
    fn run(
        &self,
        subcommand: &'static str,
        args: &[&OsStr],
        input: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, GitCmdError> {
        let mut running = self.spawn(subcommand, args, input)?;
        let mut out = Vec::new();
        let read = match running.child.stdout.take() {
            Some(mut stdout) => stdout.read_to_end(&mut out).map(|_| ()),
            None => Ok(()),
        };
        if let Err(source) = read {
            running.abort();
            return Err(GitCmdError::Spawn { subcommand, source });
        }
        running.finish()?;
        Ok(out)
    }
}

/// The `cat-file --batch-check` input line asking for `<rev>:<path>`; a path with a newline
/// cannot be asked and is `GitCmdError::Output`.
fn rev_path_line(rev: &Sha, path: &str) -> Result<Vec<u8>, GitCmdError> {
    if path.contains('\n') {
        return Err(GitCmdError::Output {
            subcommand: "cat-file",
            detail: format!("a path with a newline: {path:?}"),
        });
    }
    Ok(format!("{rev}:{path}\n").into_bytes())
}

/// One `<rev>:<path>` reply line: the blob and its size, `None` for a missing path or a
/// non-blob, `GitCmdError::Output` for an unreadable line.
fn blob_reply(line: &[u8]) -> Result<Option<(Sha, u64)>, GitCmdError> {
    // git echoes the asked name before ` missing`, and the path may hold spaces.
    if line.ends_with(b" missing") {
        return Ok(None);
    }
    match parse_header(line) {
        Some(Header::Found { sha, kind, size }) => Ok((kind == b"blob").then_some((sha, size))),
        Some(Header::Missing { .. }) => Ok(None),
        None => Err(GitCmdError::Output {
            subcommand: "cat-file",
            detail: format!("{:?}", String::from_utf8_lossy(line)),
        }),
    }
}

/// One name's answer within `peel_each`.
pub type PeelAnswer = Result<(Sha, ObjectType), GitCmdError>;

/// One name's commit answer within `peel_each_and_commit`.
pub type CommitAnswer = Result<Option<Sha>, GitCmdError>;

/// One `<rev>^{commit}` reply line: `Some` for a commit, `None` for a `missing` line (git echoes
/// the asked name first), and `GitCmdError::Output` for any other line, another type included.
fn commit_line(line: &str) -> CommitAnswer {
    if line.ends_with(" missing") {
        return Ok(None);
    }
    match parse_header(line.as_bytes()) {
        Some(Header::Found { sha, kind, .. }) if kind == b"commit" => Ok(Some(sha)),
        _ => Err(GitCmdError::Output {
            subcommand: "cat-file",
            detail: format!("{line:?}"),
        }),
    }
}

/// One `peel` reply line: `<sha> <type> <size>` for a commit, tree or blob, anything else
/// (a `missing` line, a tag, a malformed line) is `GitCmdError::Output` naming the line.
fn peel_line(line: &str) -> Result<(Sha, ObjectType), GitCmdError> {
    let unexpected = || GitCmdError::Output {
        subcommand: "cat-file",
        detail: format!("{line:?}"),
    };
    // A found object answers `<sha> <type> <size>`; `<name> missing` has two fields.
    let [name, kind, _size] = line.split(' ').collect::<Vec<_>>()[..] else {
        return Err(unexpected());
    };
    let kind = match kind {
        "commit" => ObjectType::Commit,
        "tree" => ObjectType::Tree,
        "blob" => ObjectType::Blob,
        _ => return Err(unexpected()),
    };
    let peeled = Sha::parse(name).map_err(|_| unexpected())?;
    Ok((peeled, kind))
}

/// The object name opening each non-empty `rev-list` line: with `--objects` a line may carry a
/// path after the name, in any bytes. A line without a valid name is `GitCmdError::Output`.
fn first_tokens(subcommand: &'static str, out: &[u8]) -> Result<Vec<Sha>, GitCmdError> {
    out.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let name = line.split(|&b| b == b' ').next().unwrap_or_default();
            parse_sha(name).ok_or_else(|| GitCmdError::Output {
                subcommand,
                detail: format!("{:?}", String::from_utf8_lossy(line)),
            })
        })
        .collect()
}

/// `diff-tree` arguments shared by `changed_entries` and `changed_entries_each`.
const DIFF_STDIN: [&str; 5] = ["-r", "-c", "--root", "-z", "--stdin"];

/// One record of `diff-tree -r -z --stdin` output, plain or combined, as `diff_records` hands it
/// on: a commit name, or a path with its result blob.
enum DiffRecord {
    Commit(Sha),
    Entry(Entry),
}

/// Walks `diff-tree -r -z --stdin` output, plain or combined (`-c`): each commit-name header, and
/// each path whose result side is a blob, with that blob; results that are absent or gitlinks
/// are skipped. A record of any other shape is `GitCmdError::Output`, as is any error `each`
/// returns.
fn diff_records(
    out: &[u8],
    mut each: impl FnMut(DiffRecord) -> Result<(), GitCmdError>,
) -> Result<(), GitCmdError> {
    let unexpected = |record: &[u8]| GitCmdError::Output {
        subcommand: "diff-tree",
        detail: format!("{:?}", String::from_utf8_lossy(record)),
    };
    // Records alternate: a commit name on its own, or an entry header followed by its path.
    // Without rename detection every header carries exactly one path.
    let mut records = out.split(|&b| b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let parents = record.iter().take_while(|&&b| b == b':').count();
        if parents == 0 {
            each(DiffRecord::Commit(
                parse_sha(record).ok_or_else(|| unexpected(record))?,
            ))?;
            continue;
        }
        let path = records.next().ok_or_else(|| unexpected(record))?;
        // One colon per parent, then a mode per parent and the result's, the same for shas,
        // and one status letter per parent; only the result side is read.
        let fields: Vec<&[u8]> = record[parents..].split(|&b| b == b' ').collect();
        if fields.len() != 2 * parents + 3 || fields[2 * parents + 2].len() != parents {
            return Err(unexpected(record));
        }
        if matches!(fields[parents], b"000000" | b"160000") {
            continue;
        }
        let sha = parse_sha(fields[2 * parents + 1]).ok_or_else(|| unexpected(record))?;
        each(DiffRecord::Entry(Entry::new(path.to_vec(), sha)))?;
    }
    Ok(())
}

/// One record of plain `diff-tree -r -z` output, as `tip_records` hands it on: a tip's name
/// header (only with `--stdin`), or a path with the blob on each side.
enum TipRecord {
    Tip(Sha),
    Entry(TipEntry),
}

/// Walks plain `diff-tree -r -z` output: each header that is an object name, and each path with
/// status `A`, `M`, `T` or `D`; other statuses are skipped. A side that is all zeros (the path is
/// absent there) or a gitlink carries no blob, so it reads as `None`. A record of any other shape
/// is `GitCmdError::Output`, as is any error `each` returns.
fn tip_records(
    out: &[u8],
    mut each: impl FnMut(TipRecord) -> Result<(), GitCmdError>,
) -> Result<(), GitCmdError> {
    let unexpected = |record: &[u8]| GitCmdError::Output {
        subcommand: "diff-tree",
        detail: format!("{:?}", String::from_utf8_lossy(record)),
    };
    let side = |mode: &[u8], sha: &[u8], record: &[u8]| -> Result<_, GitCmdError> {
        let sha = parse_sha(sha).ok_or_else(|| unexpected(record))?;
        let absent = mode == b"160000" || sha.as_str().bytes().all(|b| b == b'0');
        Ok((!absent).then_some(sha))
    };
    let mut records = out.split(|&b| b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let Some(header) = record.strip_prefix(b":") else {
            each(TipRecord::Tip(
                parse_sha(record).ok_or_else(|| unexpected(record))?,
            ))?;
            continue;
        };
        let path = records.next().ok_or_else(|| unexpected(record))?;
        let fields: Vec<&[u8]> = header.split(|&b| b == b' ').collect();
        let [old_mode, new_mode, old_sha, new_sha, status] = fields[..] else {
            return Err(unexpected(record));
        };
        if !matches!(status, b"A" | b"M" | b"T" | b"D") {
            continue;
        }
        each(TipRecord::Entry(TipEntry {
            path: path.to_vec(),
            old: side(old_mode, old_sha, record)?,
            new: side(new_mode, new_sha, record)?,
        }))?;
    }
    Ok(())
}

/// One name per line, for a `--stdin` or `--batch` git.
fn name_lines(shas: &[Sha]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(shas.len() * 65);
    for sha in shas {
        bytes.extend_from_slice(sha.as_str().as_bytes());
        bytes.push(b'\n');
    }
    bytes
}

fn parse_sha(bytes: &[u8]) -> Option<Sha> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|hex| Sha::parse(hex).ok())
}

/// A `cat-file --batch-check` or `--batch` header line.
enum Header<'a> {
    Found { sha: Sha, kind: &'a [u8], size: u64 },
    Missing { name: &'a [u8] },
}

/// `<sha> <type> <size>` or `<name> missing`; anything else is `None`.
fn parse_header(line: &[u8]) -> Option<Header<'_>> {
    let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
    match fields[..] {
        [name, b"missing"] => Some(Header::Missing { name }),
        [sha, kind, size] => Some(Header::Found {
            sha: parse_sha(sha)?,
            kind,
            size: std::str::from_utf8(size).ok()?.parse().ok()?,
        }),
        _ => None,
    }
}

/// Which `cat-file --batch` bodies a stream keeps.
#[derive(Clone, Copy)]
enum Keep {
    /// Blobs; one over the content cap is an error, since callers pre-filter by size.
    Blobs,
    /// Commits and tags at or under the content cap; larger ones are skipped unscanned.
    Messages,
}

/// What one `cat-file --batch` reply was.
enum Reply {
    /// An object `Keep` admits, now in the body buffer.
    Kept,
    /// A missing name or an object `Keep` does not admit, whose body was discarded.
    Skipped,
    /// stdout closed before the reply's header.
    Eof,
}

/// Longest `cat-file --batch` header read: a 64-hex name, a type and a size fit well inside.
const HEADER_MAX: u64 = 256;

/// Reads the `cat-file --batch` reply for `wanted`: the header into `header`, an admitted
/// object's body into `body`. Once framing is in doubt the bytes may be blob content, so errors
/// carry a fixed detail and never git's output.
fn read_reply(
    reader: &mut impl BufRead,
    wanted: &Sha,
    keep: Keep,
    header: &mut Vec<u8>,
    body: &mut Vec<u8>,
) -> Result<Reply, GitCmdError> {
    const SUB: &str = "cat-file";
    let io = |source| GitCmdError::Spawn {
        subcommand: SUB,
        source,
    };
    let unexpected = |detail: &str| GitCmdError::Output {
        subcommand: SUB,
        detail: detail.to_owned(),
    };
    if (&mut *reader)
        .take(HEADER_MAX)
        .read_until(b'\n', header)
        .map_err(io)?
        == 0
    {
        return Ok(Reply::Eof);
    }
    let Some(line) = header.strip_suffix(b"\n") else {
        return Err(unexpected("unreadable batch header"));
    };
    let (kind, size) = match parse_header(line) {
        Some(Header::Missing { name }) if name == wanted.as_str().as_bytes() => {
            return Ok(Reply::Skipped);
        }
        Some(Header::Found { sha, kind, size }) if sha == *wanted => (kind, size),
        Some(_) => return Err(unexpected("batch reply for another object")),
        None => return Err(unexpected("unreadable batch header")),
    };
    let under_cap = size <= crate::kinds::generic::MAX_CONTENT_BYTES;
    let kept = match keep {
        Keep::Blobs if kind == b"blob" && !under_cap => {
            return Err(unexpected("blob over the content cap"));
        }
        Keep::Blobs => kind == b"blob",
        Keep::Messages => under_cap && (kind == b"commit" || kind == b"tag"),
    };
    let mut limited = reader.take(size);
    let read = if kept {
        body.clear();
        limited.read_to_end(body).map_err(io)? as u64
    } else {
        std::io::copy(&mut limited, &mut std::io::sink()).map_err(io)?
    };
    let mut newline = [0u8; 1];
    if read != size || reader.read_exact(&mut newline).is_err() || newline != *b"\n" {
        return Err(unexpected("truncated object body"));
    }
    Ok(if kept { Reply::Kept } else { Reply::Skipped })
}

/// Reads the `cat-file --batch` reply for the tag `wanted` and returns the name on its first
/// header line, `None` when stdout ended first. A tag's first header is always `object <sha>`,
/// so only that line is bounded and held; the rest of the body goes to the sink.
fn read_tag_target(reader: &mut impl BufRead, wanted: &Sha) -> Result<Option<Sha>, GitCmdError> {
    const SUB: &str = "cat-file";
    let io = |source| GitCmdError::Spawn {
        subcommand: SUB,
        source,
    };
    let unexpected = |detail: &str| GitCmdError::Output {
        subcommand: SUB,
        detail: detail.to_owned(),
    };
    let mut header = Vec::new();
    if (&mut *reader)
        .take(HEADER_MAX)
        .read_until(b'\n', &mut header)
        .map_err(io)?
        == 0
    {
        return Ok(None);
    }
    let Some(line) = header.strip_suffix(b"\n") else {
        return Err(unexpected("unreadable batch header"));
    };
    let size = match parse_header(line) {
        Some(Header::Found { sha, kind, size }) if sha == *wanted && kind == b"tag" => size,
        Some(Header::Found { sha, .. }) if sha == *wanted => {
            return Err(unexpected("not a tag"));
        }
        Some(Header::Missing { name }) if name == wanted.as_str().as_bytes() => {
            return Err(unexpected("missing tag"));
        }
        Some(_) => return Err(unexpected("batch reply for another object")),
        None => return Err(unexpected("unreadable batch header")),
    };
    let mut body = reader.take(size);
    let mut first = Vec::new();
    let held = (&mut body)
        .take(HEADER_MAX)
        .read_until(b'\n', &mut first)
        .map_err(io)? as u64;
    let target = first
        .strip_suffix(b"\n")
        .and_then(|l| l.strip_prefix(b"object "))
        .and_then(parse_sha)
        .ok_or_else(|| unexpected("tag without an object header"))?;
    let rest = std::io::copy(&mut body, &mut std::io::sink()).map_err(io)?;
    let mut newline = [0u8; 1];
    if held + rest != size || reader.read_exact(&mut newline).is_err() || newline != *b"\n" {
        return Err(unexpected("truncated object body"));
    }
    Ok(Some(target))
}

/// A git child with its two helper threads and, under a run limit, its watchdog; `finish`
/// joins them and checks the exit status.
struct Running {
    subcommand: &'static str,
    child: Child,
    writer: Option<JoinHandle<()>>,
    drain: JoinHandle<Vec<u8>>,
    watchdog: Option<Watchdog>,
}

impl Running {
    /// Waits for git, joins the threads, and turns a non-zero exit into `Failed` with the
    /// first kept stderr line; a child the watchdog killed exits on a signal and so fails too.
    /// On an earlier parse failure call `abort` instead.
    fn finish(self) -> Result<(), GitCmdError> {
        let subcommand = self.subcommand;
        let (status, stderr) = self.exit()?;
        if status.success() {
            return Ok(());
        }
        Err(failed(subcommand, &stderr))
    }

    /// Waits for git and joins the threads, handing back the raw exit status and kept stderr
    /// for a caller that reads meaning into a non-zero exit.
    fn exit(mut self) -> Result<(ExitStatus, Vec<u8>), GitCmdError> {
        let subcommand = self.subcommand;
        self.stop_watchdog();
        let status = self.child.wait();
        let stderr = self.join();
        let status = status.map_err(|source| GitCmdError::Spawn { subcommand, source })?;
        Ok((status, stderr))
    }

    /// Kills git first (its whole group under a run limit), so a writer blocked on a full stdin
    /// pipe wakes up, then joins both threads.
    fn abort(mut self) {
        match &self.watchdog {
            // The child is not reaped yet, so its group id still names this group.
            Some(dog) => kill_group(dog.group),
            None => {
                let _ = self.child.kill();
            }
        }
        self.stop_watchdog();
        let _ = self.child.wait();
        self.join();
    }

    /// Waits for the child to exit without reaping it, then stops and joins the watchdog, so
    /// the watchdog can only ever signal a group whose leader is still unreaped.
    fn stop_watchdog(&mut self) {
        let Some(dog) = self.watchdog.take() else {
            return;
        };
        // Retried only on EINTR; any other result means the child exited or is already gone,
        // and `wait` follows either way.
        while let Err(rustix::io::Errno::INTR) = waitid(
            WaitId::Pid(dog.group),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {}
        drop(dog.stop);
        let _ = dog.thread.join();
    }

    /// Joins the writer and the stderr drain; a panicked thread keeps nothing.
    fn join(self) -> Vec<u8> {
        if let Some(writer) = self.writer {
            let _ = writer.join();
        }
        self.drain.join().unwrap_or_default()
    }
}

/// `Failed` carrying the first kept stderr line.
fn failed(subcommand: &'static str, stderr: &[u8]) -> GitCmdError {
    let text = String::from_utf8_lossy(stderr);
    GitCmdError::Failed {
        subcommand,
        stderr: text.lines().next().unwrap_or_default().trim().to_owned(),
    }
}

/// Kills a child's process group once its run limit passes, unless stopped first.
struct Watchdog {
    group: Pid,
    /// Dropped to stop the watchdog before the limit.
    stop: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl Watchdog {
    /// Starts the watchdog for `child`, spawned as its own group's leader; `None` when the
    /// child's pid cannot name a group, which leaves it unlimited.
    fn start(child: &Child, limit: Duration) -> Option<Watchdog> {
        let group = i32::try_from(child.id()).ok().and_then(Pid::from_raw)?;
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(limit) {
                kill_group(group);
            }
        });
        Some(Watchdog {
            group,
            stop,
            thread,
        })
    }
}

/// SIGKILL to every process in `group`; one already gone is fine.
fn kill_group(group: Pid) {
    let _ = kill_process_group(group, Signal::KILL);
}

/// Why a plumbing call failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GitCmdError {
    /// git could not be started, or its output could not be read.
    #[error("cannot run git {subcommand}")]
    Spawn {
        /// The subcommand.
        subcommand: &'static str,
        /// The io error.
        #[source]
        source: std::io::Error,
    },
    /// git exited non-zero.
    #[error("git {subcommand} failed: {stderr}")]
    Failed {
        /// The subcommand.
        subcommand: &'static str,
        /// Its first stderr line, trimmed.
        stderr: String,
    },
    /// git exited 0 with output this module cannot read.
    #[error("unexpected git {subcommand} output: {detail}")]
    Output {
        /// The subcommand.
        subcommand: &'static str,
        /// What was unexpected.
        detail: String,
    },
}
