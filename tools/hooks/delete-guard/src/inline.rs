//! Inline interpreter code (`python -c`, `node -e`, `perl -e`, `ruby -e`).
//!
//! The guard cannot run the code to see what it deletes. It reads the code's
//! names (identifiers joined by `.`) and refuses the command when one of them
//! is a delete call or a call that starts another process. This is a name
//! check, not a parser of each language: code that deletes through a name not
//! in these lists passes, and the write sandbox (ADR-041 layer 2) is the
//! layer for it.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Python,
    Node,
    Perl,
    Ruby,
}

impl Lang {
    pub fn for_program(name: &str) -> Option<Lang> {
        if name.starts_with("python") || name == "pypy" || name == "pypy3" {
            return Some(Lang::Python);
        }
        match name {
            "node" | "nodejs" => Some(Lang::Node),
            "perl" => Some(Lang::Perl),
            "ruby" => Some(Lang::Ruby),
            _ => None,
        }
    }

    /// The options that take inline code.
    pub fn code_flags(self) -> &'static [&'static str] {
        match self {
            Lang::Python => &["-c"],
            Lang::Node => &["-e", "--eval", "-p", "--print"],
            Lang::Perl => &["-e", "-E"],
            Lang::Ruby => &["-e"],
        }
    }
}

/// Full dotted names, or prefixes ending in `.` or `*`.
const PYTHON: &[&str] = &[
    "os.remove",
    "os.unlink",
    "os.rmdir",
    "os.removedirs",
    "os.system",
    "os.popen",
    "os.truncate",
    "os.exec*",
    "os.spawn*",
    "os.posix_spawn*",
    "shutil.rmtree",
    "shutil.move",
    "subprocess",
    "subprocess.*",
];
/// A last name segment that matches whatever object it is called on
/// (`Path(x).unlink()`, `p.rmdir()`).
const PYTHON_METHODS: &[&str] = &["unlink", "rmdir", "rmtree", "removedirs"];

const NODE: &[&str] = &[
    "child_process",
    "fs.rm",
    "fs.rmSync",
    "fs.unlink",
    "fs.unlinkSync",
    "fs.rmdir",
    "fs.rmdirSync",
    "fs.truncate",
    "fs.truncateSync",
    "fs.promises.*",
];
const NODE_METHODS: &[&str] = &[
    "rm",
    "rmSync",
    "unlink",
    "unlinkSync",
    "rmdir",
    "rmdirSync",
    "truncate",
    "truncateSync",
    "execSync",
    "exec",
    "execFile",
    "execFileSync",
    "spawn",
    "spawnSync",
    "fork",
];

const PERL_METHODS: &[&str] = &[
    "unlink",
    "rmdir",
    "system",
    "exec",
    "qx",
    "truncate",
    "rmtree",
    "remove_tree",
];

const RUBY: &[&str] = &[
    "File.delete",
    "File.unlink",
    "FileUtils.*",
    "Dir.rmdir",
    "Dir.delete",
    "Dir.unlink",
    "Open3.*",
    "IO.popen",
];
const RUBY_METHODS: &[&str] = &[
    "system",
    "exec",
    "spawn",
    "truncate",
    "rm_rf",
    "rm_r",
    "rm",
    "remove_dir",
    "remove_entry",
];

/// The first delete or process-start name in `code`, if any.
pub fn delete_call(lang: Lang, code: &str) -> Option<String> {
    // Backticks run a shell command in perl and ruby (`%x` too in ruby).
    if matches!(lang, Lang::Perl | Lang::Ruby) && code.contains('`') {
        return Some("a backtick command".into());
    }
    if lang == Lang::Ruby && code.contains("%x") {
        return Some("%x".into());
    }
    let (full, methods): (&[&str], &[&str]) = match lang {
        Lang::Python => (PYTHON, PYTHON_METHODS),
        Lang::Node => (NODE, NODE_METHODS),
        Lang::Perl => (&[], PERL_METHODS),
        Lang::Ruby => (RUBY, RUBY_METHODS),
    };
    for name in names(code) {
        let last = name.rsplit('.').next().unwrap_or(&name);
        if methods.contains(&last) {
            return Some(name);
        }
        for pat in full {
            let hit = if let Some(prefix) = pat.strip_suffix('*') {
                name.starts_with(prefix)
            } else {
                name == *pat || name.starts_with(&format!("{pat}."))
            };
            if hit {
                return Some(name);
            }
        }
    }
    None
}

/// Dotted names in source text: `[A-Za-z_$][A-Za-z0-9_$]*(\.name)*`.
fn names(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        let t = cur.trim_matches('.').to_string();
        if !t.is_empty() && !t.starts_with(|c: char| c.is_ascii_digit()) {
            out.push(t);
        }
        cur.clear();
    };
    for c in code.chars() {
        if c.is_alphanumeric() || c == '_' || c == '$' || c == '.' {
            cur.push(c);
        } else {
            flush(&mut cur, &mut out);
        }
    }
    flush(&mut cur, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_calls() {
        assert!(delete_call(Lang::Python, "import os; os.remove('x')").is_some());
        assert!(delete_call(Lang::Python, "import shutil;shutil.rmtree(p)").is_some());
        assert!(
            delete_call(Lang::Python, "from pathlib import Path; Path('a').unlink()").is_some()
        );
        assert!(delete_call(Lang::Python, "import subprocess; subprocess.run(['ls'])").is_some());
        assert!(delete_call(Lang::Python, "os.execvp('rm', [])").is_some());
        assert_eq!(
            delete_call(
                Lang::Python,
                "import json,sys; print(json.load(sys.stdin)['a'])"
            ),
            None
        );
    }

    #[test]
    fn other_languages() {
        assert!(delete_call(Lang::Node, "require('fs').rmSync('x',{recursive:true})").is_some());
        assert!(delete_call(Lang::Node, "require('child_process').execSync('ls')").is_some());
        assert_eq!(
            delete_call(Lang::Node, "console.log(JSON.parse(process.argv[1]))"),
            None
        );
        assert!(delete_call(Lang::Perl, "unlink 'x'").is_some());
        assert!(delete_call(Lang::Perl, "print `ls`").is_some());
        assert_eq!(delete_call(Lang::Perl, "print 1+1"), None);
        assert!(delete_call(Lang::Ruby, "require 'fileutils'; FileUtils.rm_rf('x')").is_some());
        assert!(delete_call(Lang::Ruby, "File.delete('x')").is_some());
        assert_eq!(delete_call(Lang::Ruby, "puts 1"), None);
    }
}
