//! A small SQL lexer: enough to split statements, find `DELETE`, `DROP` and
//! `TRUNCATE` outside strings, quoted identifiers and comments, and turn a
//! simple SQLite `DELETE` into the `SELECT` that lists the rows it deletes.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tok {
    /// A keyword or a bare identifier.
    Word,
    /// `"x"`, `[x]`, `` `x` ``.
    QuotedIdent,
    Str,
    Num,
    Punct(char),
}

#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone)]
pub struct Statement {
    pub text: String,
    pub tokens: Vec<Token>,
}

impl Statement {
    fn word(&self, i: usize) -> Option<String> {
        let t = self.tokens.get(i)?;
        (t.tok == Tok::Word).then(|| self.text[t.start..t.end].to_ascii_uppercase())
    }

    fn is_word(&self, i: usize, w: &str) -> bool {
        self.word(i).as_deref() == Some(w)
    }

    fn slice(&self, from: usize, to: usize) -> &str {
        if from >= to || from >= self.tokens.len() {
            return "";
        }
        let end = self.tokens[to.min(self.tokens.len()) - 1].end;
        &self.text[self.tokens[from].start..end]
    }

    /// True when the statement holds a keyword that deletes or overwrites
    /// data anywhere: `DELETE`, `DROP`, `TRUNCATE`, `UPDATE` (also
    /// `ON CONFLICT DO UPDATE`), `REPLACE` (also `INSERT OR REPLACE`),
    /// `MERGE`.
    pub fn deletes(&self) -> bool {
        (0..self.tokens.len()).any(|i| {
            matches!(
                self.word(i).as_deref(),
                Some("DELETE" | "DROP" | "TRUNCATE" | "UPDATE" | "REPLACE" | "MERGE")
            )
        })
    }

    /// The SQLite functions and keywords whose value changes between two runs
    /// of the same statement (`random()`, `'now'`, `changes()`, …). A delete
    /// that uses one deletes rows its dry run did not list (R2-M4).
    pub fn nondeterministic(&self) -> Option<String> {
        for (i, t) in self.tokens.iter().enumerate() {
            match t.tok {
                Tok::Word => {
                    let w = self.word(i).unwrap_or_default();
                    let call = self.tokens.get(i + 1).map(|n| &n.tok) == Some(&Tok::Punct('('));
                    let is_fn = call
                        && matches!(
                            w.as_str(),
                            "RANDOM" | "RANDOMBLOB" | "CHANGES" | "TOTAL_CHANGES" | "LAST_INSERT_ROWID"
                        );
                    let is_kw = matches!(w.as_str(), "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME");
                    if is_fn || is_kw {
                        return Some(w);
                    }
                }
                Tok::Str => {
                    let v = self.text[t.start..t.end].trim_matches('\'').trim().to_ascii_lowercase();
                    if v == "now" {
                        return Some("'now'".into());
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// The table of an `INSERT` (also `WITH … INSERT`), as written.
    pub fn insert_table(&self) -> Option<String> {
        let ins = (0..self.tokens.len()).find(|&i| self.is_word(i, "INSERT"))?;
        let into = (ins..self.tokens.len()).find(|&i| self.is_word(i, "INTO"))?;
        let start = into + 1;
        let end = if self.tokens.get(start + 1).map(|t| &t.tok) == Some(&Tok::Punct('.')) {
            start + 3
        } else {
            start + 1
        };
        if end > self.tokens.len() {
            return None;
        }
        Some(self.slice(start, end).to_string())
    }

    /// True when the statement holds `word` as a keyword.
    pub fn has_word(&self, word: &str) -> bool {
        (0..self.tokens.len()).any(|i| self.is_word(i, word))
    }

    /// The first keyword of the statement, upper case.
    pub fn first_word(&self) -> String {
        self.word(0).unwrap_or_default()
    }
}

/// Split SQL text into statements (on `;` outside strings and comments).
/// Returns an error for an unterminated string, identifier or comment.
pub fn statements(sql: &str) -> Result<Vec<Statement>, String> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut cur_start = 0usize;
    let mut tokens: Vec<Token> = Vec::new();
    let mut i = 0;
    let push_stmt =
        |out: &mut Vec<Statement>, tokens: &mut Vec<Token>, start: usize, end: usize| {
            if tokens.is_empty() {
                return;
            }
            let text = sql[start..end].to_string();
            let base = start;
            let toks = tokens
                .drain(..)
                .map(|t| Token {
                    tok: t.tok,
                    start: t.start - base,
                    end: t.end - base,
                })
                .collect();
            out.push(Statement { text, tokens: toks });
        };
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let Some(end) = sql[i + 2..].find("*/") else {
                    return Err("unterminated /* comment".into());
                };
                i = i + 2 + end + 2;
            }
            b'\'' | b'"' | b'`' => {
                let start = i;
                i += 1;
                loop {
                    if i >= b.len() {
                        return Err("unterminated quoted text".into());
                    }
                    if b[i] == c {
                        if b.get(i + 1) == Some(&c) {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let tok = if c == b'\'' {
                    Tok::Str
                } else {
                    Tok::QuotedIdent
                };
                tokens.push(Token { tok, start, end: i });
            }
            b'[' => {
                let start = i;
                let Some(end) = sql[i..].find(']') else {
                    return Err("unterminated [identifier]".into());
                };
                i += end + 1;
                tokens.push(Token {
                    tok: Tok::QuotedIdent,
                    start,
                    end: i,
                });
            }
            b'$' if b
                .get(i + 1)
                .is_some_and(|n| *n == b'$' || n.is_ascii_alphabetic() || *n == b'_') =>
            {
                // PostgreSQL dollar quoting: $tag$ … $tag$.
                let start = i;
                let tag_end = sql[i + 1..].find('$').map(|e| i + 1 + e);
                match tag_end {
                    Some(te)
                        if sql[i + 1..te]
                            .chars()
                            .all(|ch| ch.is_alphanumeric() || ch == '_') =>
                    {
                        let tag = &sql[i..=te];
                        let Some(close) = sql[te + 1..].find(tag) else {
                            return Err("unterminated dollar-quoted text".into());
                        };
                        i = te + 1 + close + tag.len();
                        tokens.push(Token {
                            tok: Tok::Str,
                            start,
                            end: i,
                        });
                    }
                    _ => {
                        i += 1;
                        tokens.push(Token {
                            tok: Tok::Punct('$'),
                            start,
                            end: i,
                        });
                    }
                }
            }
            b';' => {
                push_stmt(&mut out, &mut tokens, cur_start, i);
                i += 1;
                cur_start = i;
            }
            _ if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                let start = i;
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric()
                        || b[i] == b'_'
                        || b[i] == b'$'
                        || b[i] >= 0x80)
                {
                    i += 1;
                }
                tokens.push(Token {
                    tok: Tok::Word,
                    start,
                    end: i,
                });
            }
            _ if c.is_ascii_digit() => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                    i += 1;
                }
                tokens.push(Token {
                    tok: Tok::Num,
                    start,
                    end: i,
                });
            }
            _ => {
                let ch = sql[i..].chars().next().unwrap_or('?');
                tokens.push(Token {
                    tok: Tok::Punct(ch),
                    start: i,
                    end: i + ch.len_utf8(),
                });
                i += ch.len_utf8();
            }
        }
    }
    push_stmt(&mut out, &mut tokens, cur_start, sql.len());
    Ok(out)
}

/// How the SQLite dry run lists one deleting statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqliteDelete {
    /// `DELETE FROM <table> … [WHERE …]`: the table as written and the
    /// `SELECT` that returns the rowid of every deleted row.
    Rows { table: String, select: String },
    /// `UPDATE <table> SET … [WHERE …]`: the rows it overwrites.
    Updates { table: String, select: String },
    /// `DROP TABLE|INDEX|VIEW|TRIGGER [IF EXISTS] <name>`.
    Drop {
        kind: String,
        name: String,
        if_exists: bool,
    },
    /// A plain `INSERT` into `table`: it deletes rows only through a
    /// trigger, a `REPLACE` conflict clause of the table, or a foreign-key
    /// action, which the dry run looks for in the schema (R2-M4).
    Insert { table: String },
    /// A deleting statement the dry run cannot list exactly, and why.
    Unlisted(String),
}

pub fn sqlite_delete(st: &Statement) -> SqliteDelete {
    let first = st.word(0).unwrap_or_default();
    if st.deletes() {
        if let Some(f) = st.nondeterministic() {
            return SqliteDelete::Unlisted(format!(
                "the statement uses {f}, so a second run deletes other rows than the list: {}",
                st.text.trim()
            ));
        }
    } else if let Some(table) = st.insert_table() {
        return SqliteDelete::Insert { table };
    }
    let n = st.tokens.len();
    if first == "DELETE" {
        if !st.is_word(1, "FROM") {
            return SqliteDelete::Unlisted(format!("unexpected DELETE form: {}", st.text.trim()));
        }
        // The qualified table name: name or schema.name.
        let mut j = 3;
        if st.tokens.get(3).map(|t| &t.tok) == Some(&Tok::Punct('.')) {
            j = 5;
        }
        if j > n {
            return SqliteDelete::Unlisted(format!("no table in: {}", st.text.trim()));
        }
        let table = st.slice(2, j).to_string();
        // Find WHERE / RETURNING / ORDER / LIMIT at nesting depth 0.
        let mut depth = 0i32;
        let (mut where_at, mut end_at) = (None, n);
        for k in j..n {
            match st.tokens[k].tok {
                Tok::Punct('(') => depth += 1,
                Tok::Punct(')') => depth -= 1,
                _ if depth == 0 => match st.word(k).as_deref() {
                    Some("WHERE") if where_at.is_none() => where_at = Some(k),
                    Some("RETURNING") => {
                        end_at = k;
                        break;
                    }
                    Some("ORDER") | Some("LIMIT") => {
                        return SqliteDelete::Unlisted(format!(
                            "DELETE with ORDER BY or LIMIT: {}",
                            st.text.trim()
                        ))
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        let from_rest = st.slice(j, where_at.unwrap_or(end_at));
        let where_clause = where_at.map(|w| st.slice(w, end_at)).unwrap_or("");
        let select = format!("SELECT rowid FROM {table} {from_rest} {where_clause}")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        return SqliteDelete::Rows { table, select };
    }
    if first == "UPDATE" {
        // UPDATE [OR …] table SET … [FROM …] [WHERE …] [RETURNING …]
        let mut j = 1;
        if st.is_word(1, "OR") {
            j = 3;
        }
        let start = j;
        let mut end = j + 1;
        if st.tokens.get(j + 1).map(|t| &t.tok) == Some(&Tok::Punct('.')) {
            end = j + 3;
        }
        if !st.is_word(end, "SET") {
            return SqliteDelete::Unlisted(format!("unexpected UPDATE form: {}", st.text.trim()));
        }
        let table = st.slice(start, end).to_string();
        let mut depth = 0i32;
        let (mut where_at, mut end_at) = (None, n);
        for k in end..n {
            match st.tokens[k].tok {
                Tok::Punct('(') => depth += 1,
                Tok::Punct(')') => depth -= 1,
                _ if depth == 0 => match st.word(k).as_deref() {
                    Some("WHERE") if where_at.is_none() => where_at = Some(k),
                    Some("RETURNING") => {
                        end_at = k;
                        break;
                    }
                    Some("FROM" | "ORDER" | "LIMIT") => {
                        return SqliteDelete::Unlisted(format!(
                            "UPDATE with FROM, ORDER BY or LIMIT: {}",
                            st.text.trim()
                        ))
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        let where_clause = where_at.map(|w| st.slice(w, end_at)).unwrap_or("");
        let select = format!("SELECT rowid FROM {table} {where_clause}")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        return SqliteDelete::Updates { table, select };
    }
    if first == "DROP" {
        let kind = st.word(1).unwrap_or_default();
        if !matches!(kind.as_str(), "TABLE" | "INDEX" | "VIEW" | "TRIGGER") {
            return SqliteDelete::Unlisted(format!("DROP {kind}: {}", st.text.trim()));
        }
        let (if_exists, at) = if st.is_word(2, "IF") && st.is_word(3, "EXISTS") {
            (true, 4)
        } else {
            (false, 2)
        };
        let end = if st.tokens.get(at + 1).map(|t| &t.tok) == Some(&Tok::Punct('.')) {
            at + 3
        } else {
            at + 1
        };
        if end != n {
            return SqliteDelete::Unlisted(format!("unexpected DROP form: {}", st.text.trim()));
        }
        return SqliteDelete::Drop {
            kind,
            name: st.slice(at, end).to_string(),
            if_exists,
        };
    }
    SqliteDelete::Unlisted(format!(
        "a statement that deletes as part of another statement: {}",
        st.text.trim()
    ))
}

/// SQLite input as the `sqlite3` shell reads it: dot-commands (a line that
/// starts with `.` between statements) and SQL text.
pub fn split_sqlite_input(input: &str) -> (Vec<String>, String) {
    let mut dots = Vec::new();
    let mut sql = String::new();
    for line in input.split_inclusive('\n') {
        let pending = statements(&sql).map(|s| !s.is_empty()).unwrap_or(true)
            && !sql.trim_end().ends_with(';');
        if !pending && line.trim_start().starts_with('.') {
            dots.push(line.trim().to_string());
        } else {
            sql.push_str(line);
        }
    }
    (dots, sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_only_outside_strings_and_comments() {
        let s = statements("SELECT 'DELETE' -- DROP\n, \"drop\" FROM t /* delete */").unwrap();
        assert!(!s[0].deletes());
        let s = statements("select 1; delete from t where a = ';'").unwrap();
        assert_eq!(s.len(), 2);
        assert!(s[1].deletes());
    }

    #[test]
    fn delete_becomes_select() {
        let s = &statements(
            "DELETE FROM main.\"t x\" AS a WHERE a.id IN (SELECT 1 LIMIT 1) RETURNING id",
        )
        .unwrap()[0];
        assert_eq!(
            sqlite_delete(s),
            SqliteDelete::Rows {
                table: "main.\"t x\"".into(),
                select: "SELECT rowid FROM main.\"t x\" AS a WHERE a.id IN (SELECT 1 LIMIT 1)"
                    .into()
            }
        );
        let s = &statements("delete from t").unwrap()[0];
        assert_eq!(
            sqlite_delete(s),
            SqliteDelete::Rows {
                table: "t".into(),
                select: "SELECT rowid FROM t".into()
            }
        );
        let s = &statements("DELETE FROM t ORDER BY a LIMIT 3").unwrap()[0];
        assert!(matches!(sqlite_delete(s), SqliteDelete::Unlisted(_)));
        let s = &statements("WITH x AS (SELECT 1) DELETE FROM t").unwrap()[0];
        assert!(matches!(sqlite_delete(s), SqliteDelete::Unlisted(_)));
    }

    #[test]
    fn drop_forms() {
        let s = &statements("DROP TABLE IF EXISTS t").unwrap()[0];
        assert_eq!(
            sqlite_delete(s),
            SqliteDelete::Drop {
                kind: "TABLE".into(),
                name: "t".into(),
                if_exists: true
            }
        );
        let s = &statements("UPDATE t SET v = '' WHERE id > 1").unwrap()[0];
        assert_eq!(
            sqlite_delete(s),
            SqliteDelete::Updates {
                table: "t".into(),
                select: "SELECT rowid FROM t WHERE id > 1".into()
            }
        );
        let s = &statements("INSERT OR REPLACE INTO t VALUES (1)").unwrap()[0];
        assert!(s.deletes());
        assert!(matches!(sqlite_delete(s), SqliteDelete::Unlisted(_)));
        let s = &statements("ALTER TABLE t DROP COLUMN c").unwrap()[0];
        assert!(matches!(sqlite_delete(s), SqliteDelete::Unlisted(_)));
    }

    #[test]
    fn dot_commands_are_split() {
        let (dots, sql) = split_sqlite_input(".tables\nDELETE FROM t\n WHERE a;\n.read x.sql\n");
        assert_eq!(dots, vec![".tables", ".read x.sql"]);
        assert!(sql.contains("DELETE"));
    }

    #[test]
    fn unterminated_is_an_error() {
        assert!(statements("DELETE FROM t WHERE a = 'x").is_err());
    }
}
