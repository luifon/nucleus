//! What the walker finds (`Op`) and what a dry run lists (`Item`).

use crate::find;
use crate::fsx::Target;
use std::path::PathBuf;

/// One delete action found in a command, with everything its dry run needs.
/// Nothing in an `Op` is run: the dry run reads the file system, git objects
/// (read-only git), the docker daemon's API or an SQLite file opened
/// read-only.
#[derive(Debug, Clone)]
pub enum Op {
    Rm {
        targets: Vec<Target>,
        recursive: bool,
        empty_dirs: bool,
    },
    Rmdir {
        targets: Vec<Target>,
        parents: bool,
    },
    Unlink {
        target: Target,
    },
    /// `find` with `-delete` or `-exec rm|rmdir|unlink`.
    Find {
        cwd: PathBuf,
        spec: Box<find::Spec>,
    },
    /// `… | xargs rm`: the input the guard computed itself.
    Xargs {
        cwd: PathBuf,
        input: Vec<u8>,
        xargs: XargsSpec,
    },
    /// `git clean` with the user's clean arguments (run as `--dry-run`).
    GitClean {
        cwd: PathBuf,
        args: Vec<String>,
    },
    GitResetHard {
        cwd: PathBuf,
        target: String,
    },
    /// `git checkout -f`, `git switch -f|--discard-changes`, `git checkout
    /// [<tree>] -- <paths>`, `git restore <paths>`: local changes lost.
    GitDiscard {
        cwd: PathBuf,
        /// The commit the files come from (`None`: the index).
        source: Option<String>,
        /// Pathspecs; `None` for the whole tree.
        paths: Option<Vec<String>>,
        /// Branch or commit switched to (untracked files it overwrites).
        switch_to: Option<String>,
        /// The index is reset too (staged changes are lost).
        staged: bool,
    },
    /// Refs deleted or moved: `git branch -D|-f|-M|-C`, `git tag -d`,
    /// `git update-ref`.
    GitRefs {
        cwd: PathBuf,
        changes: Vec<RefChange>,
    },
    Docker {
        kind: DockerKind,
    },
    /// `rsync --delete`, both ends local, options the guard reads.
    Rsync {
        cwd: PathBuf,
        sources: Vec<String>,
        dest: String,
        links: bool,
    },
    /// `truncate`, and `>` / `>|` / `&>` / `<>` onto an existing file.
    Truncate {
        targets: Vec<Target>,
        how: &'static str,
    },
    Sqlite {
        db: Target,
        statements: Vec<String>,
    },
    /// `mv`/`cp`/`install` onto existing paths, `dd of=`, in-place edits
    /// (`sed -i`, `perl -i`, `ruby -i`, `gawk -i inplace`, `sponge`).
    Overwrite {
        dests: Vec<crate::overwrite::Dest>,
        how: String,
    },
    /// `git rm [--cached] <pathspec>…`.
    GitRm {
        cwd: PathBuf,
        pathspecs: Vec<String>,
        cached: bool,
    },
    /// `git stash drop [<n>]` (`Some(n)`) or `git stash clear` (`None`).
    GitStash {
        cwd: PathBuf,
        which: Option<usize>,
    },
    /// A target outside every folder by nature: a remote, a database server,
    /// another machine, a container. Always the operator.
    External {
        line: String,
        why: String,
    },
    /// A delete the dry run cannot list. Always the operator.
    Unlisted {
        what: String,
        why: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefChange {
    /// The ref is deleted.
    Delete { refname: String, shown: String },
    /// The ref is set to `to` (a revision), replacing what it points at.
    Set {
        refname: String,
        shown: String,
        to: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XargsSpec {
    pub null: bool,
    pub delimiter: Option<char>,
    pub replace: Option<String>,
    pub eof: Option<String>,
    /// `-r` / `--no-run-if-empty`.
    pub no_run_if_empty: bool,
    /// The command xargs runs (`rm -rf`, `rmdir`, `unlink`), initial args.
    pub command: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerKind {
    Containers { names: Vec<String>, volumes: bool },
    Images { names: Vec<String> },
    Volumes { names: Vec<String> },
    Networks { names: Vec<String> },
    Prune { what: String, args: Vec<String> },
}

/// One line of the dry-run list.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Item {
    /// The line shown to the session and hashed.
    pub line: String,
    /// Real file system paths the item deletes or changes, for the folder
    /// checks.
    pub paths: Vec<PathBuf>,
    /// Set when the item is outside every folder by nature: always for the
    /// operator.
    pub external: Option<String>,
    /// The folder of an item that is not a file (a git ref or commit):
    /// checked against the allowed folders, not against the protected ones.
    pub location: Option<PathBuf>,
}

impl Item {
    /// A path item. `written` is the path as the command writes it; when it
    /// differs from the real path both are shown.
    pub fn path(kind: &str, real: PathBuf, written: Option<&PathBuf>) -> Self {
        let line = match written {
            Some(w) if *w != real => {
                format!("{kind} {} (written as {})", real.display(), w.display())
            }
            _ => format!("{kind} {}", real.display()),
        };
        Item {
            line,
            paths: vec![real],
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
            location: Some(crate::fsx::canonical_prefix(folder)),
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

    pub fn extend(&mut self, other: Listing) {
        self.items.extend(other.items);
        self.unlisted.extend(other.unlisted);
    }
}
