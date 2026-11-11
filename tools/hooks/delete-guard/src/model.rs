//! What the parser finds (`Op`) and what a dry run lists (`Item`).

use std::path::PathBuf;

/// One delete action found in a command, with everything its dry run needs.
/// Paths are absolute; `cwd` is the folder the action runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// `rm`: operands after glob expansion.
    Rm {
        paths: Vec<PathBuf>,
        recursive: bool,
        empty_dirs: bool,
    },
    /// `rmdir [-p]`: operands as written (for `-p`) and absolute.
    Rmdir {
        paths: Vec<(String, PathBuf)>,
        parents: bool,
        cwd: PathBuf,
    },
    /// `unlink`.
    Unlink { path: PathBuf },
    /// `find` with `-delete` or `-exec rm|rmdir|unlink`: the arguments of the
    /// dry-run `find` that prints exactly the deleted paths (NUL-separated).
    Find {
        program: String,
        cwd: PathBuf,
        dry_args: Vec<String>,
        recursive: bool,
    },
    /// `… | xargs rm`: the producing stages are run (they are read-only
    /// programs) and their output is split the way xargs splits it.
    Xargs {
        cwd: PathBuf,
        producers: Vec<Vec<String>>,
        stdin: Option<Vec<u8>>,
        xargs: XargsSpec,
    },
    GitClean {
        program: String,
        cwd: PathBuf,
        global: Vec<String>,
        dry_args: Vec<String>,
    },
    GitResetHard {
        program: String,
        cwd: PathBuf,
        global: Vec<String>,
        target: String,
    },
    GitBranchDelete {
        program: String,
        cwd: PathBuf,
        global: Vec<String>,
        names: Vec<String>,
        remote: bool,
    },
    /// A destructive push: its target is a remote, always for the operator.
    GitPush {
        cwd: PathBuf,
        remote: String,
        refspecs: Vec<String>,
        flags: Vec<String>,
    },
    Docker {
        program: String,
        cwd: PathBuf,
        global: Vec<String>,
        kind: DockerKind,
    },
    /// `rsync` with a delete option, both ends local.
    Rsync {
        program: String,
        cwd: PathBuf,
        args: Vec<String>,
        dest: PathBuf,
    },
    /// `rsync` with a delete option that the dry run cannot list exactly
    /// (a remote end, `--remove-source-files`).
    RsyncUnlisted {
        cwd: PathBuf,
        args: Vec<String>,
        why: String,
    },
    /// `truncate`, and `>` / `>|` / `&>` onto an existing file.
    Truncate {
        paths: Vec<PathBuf>,
        how: &'static str,
    },
    Sqlite {
        program: String,
        cwd: PathBuf,
        db: PathBuf,
        statements: Vec<String>,
    },
    /// SQL that deletes through a database server (`psql`).
    ServerSql {
        client: String,
        cwd: PathBuf,
        args: Vec<String>,
        statements: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XargsSpec {
    pub null: bool,
    pub delimiter: Option<char>,
    pub replace: Option<String>,
    pub eof: Option<String>,
    /// The command xargs runs (`rm -rf`, `rmdir`, `unlink`), initial args.
    pub command: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerKind {
    Containers { names: Vec<String>, volumes: bool },
    Images { names: Vec<String> },
    Volumes { names: Vec<String> },
    Prune { what: String, args: Vec<String> },
}

/// One line of the dry-run list.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Item {
    /// The line shown to the session and hashed.
    pub line: String,
    /// File system paths the item deletes or changes, for the folder checks.
    pub paths: Vec<PathBuf>,
    /// Set when the item is outside every folder by nature (a remote, a
    /// database server, a docker volume): always for the operator.
    pub external: Option<String>,
    /// The folder of an item that is not a file (a git branch or commit):
    /// checked against the allowed folders, not against the protected ones.
    pub location: Option<PathBuf>,
}

impl Item {
    pub fn path(kind: &str, p: PathBuf) -> Self {
        Item {
            line: format!("{kind} {}", p.display()),
            paths: vec![p],
            external: None,
            location: None,
        }
    }

    pub fn external(line: String, why: &str) -> Self {
        Item {
            line,
            paths: vec![],
            external: Some(why.to_string()),
            location: None,
        }
    }

    pub fn other(line: String) -> Self {
        Item {
            line,
            paths: vec![],
            external: None,
            location: None,
        }
    }

    /// An item that is not a file, kept in the repository at `folder`.
    pub fn in_folder(line: String, folder: &std::path::Path) -> Self {
        Item {
            line,
            paths: vec![],
            external: None,
            location: Some(crate::words::canonical_prefix(folder)),
        }
    }
}

/// The result of the dry run of one `Op`.
#[derive(Debug, Default, Clone)]
pub struct Listing {
    pub items: Vec<Item>,
    /// Parts the dry run could not list exactly; always for the operator.
    pub unlisted: Vec<String>,
}

impl Listing {
    pub fn items(items: Vec<Item>) -> Self {
        Listing {
            items,
            unlisted: vec![],
        }
    }

    pub fn unlisted(why: impl Into<String>) -> Self {
        Listing {
            items: vec![],
            unlisted: vec![why.into()],
        }
    }
}
