//! Deliberately small Nginx reader. Never load modules, execute the input, or
//! read includes beyond the directory selected for migration.
use super::{Node, Report};
use crate::expand::{Reader, files};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) fn read(input: &Path, report: &mut Report) -> Result<Vec<Node>, String> {
    let input = input
        .canonicalize()
        .map_err(|e| format!("cannot open {}: {e}", input.display()))?;
    let directory = input.is_dir();
    let base = if directory {
        input.as_path()
    } else {
        input.parent().ok_or("missing input directory")?
    };
    let mut import = Import {
        reader: Reader::default(),
        base,
        stack: Vec::new(),
        count: 0,
    };
    let mut nodes = Vec::new();
    if directory {
        for path in files(base, "*")? {
            nodes.extend(import.file(&path, 0, report)?);
        }
    } else {
        nodes = import.file(&input, 0, report)?;
    }
    Ok(nodes)
}

struct Import<'a> {
    reader: Reader,
    base: &'a Path,
    stack: Vec<PathBuf>,
    count: usize,
}

impl Import<'_> {
    fn file(
        &mut self,
        path: &Path,
        depth: usize,
        report: &mut Report,
    ) -> Result<Vec<Node>, String> {
        if self.stack.len() >= 32 {
            return Err("too many nested Nginx includes".into());
        }
        let full = path
            .canonicalize()
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if !full.starts_with(self.base) {
            return Err("Nginx include outside input directory".into());
        }
        if self.stack.contains(&full) {
            return Err("Nginx include cycle".into());
        }
        let content = self.reader.read(&full)?;
        self.stack.push(full);
        let mut lex = Lexer {
            file: Arc::new(path.to_path_buf()),
            line: 1,
            input: content.chars().peekable(),
        };
        let result = self.block(&mut lex, false, depth, report);
        self.stack.pop();
        result
    }

    fn block(
        &mut self,
        lex: &mut Lexer<'_>,
        nested: bool,
        depth: usize,
        report: &mut Report,
    ) -> Result<Vec<Node>, String> {
        if depth > 64 {
            return Err(lex.err("too many nested blocks"));
        }
        let mut nodes = Vec::new();
        loop {
            let Some((line, args, delimiter)) = lex.statement()? else {
                if nested {
                    return Err(lex.err("missing closing brace"));
                }
                break;
            };
            if delimiter == '}' {
                if !nested || !args.is_empty() {
                    return Err(lex.err("unexpected closing brace or missing semicolon"));
                }
                break;
            }
            if args.is_empty() {
                return Err(lex.err("missing directive"));
            }
            self.count += 1;
            if self.count > 100_000 {
                return Err(lex.err("too many Nginx directives"));
            }
            let children = if delimiter == '{' {
                Some(self.block(lex, true, depth + 1, report)?)
            } else {
                None
            };
            let node = Node {
                file: Arc::clone(&lex.file),
                line,
                words: args,
                children,
            };
            if node.name() == "include" && node.children.is_none() {
                let [pattern] = node.args() else {
                    return Err(lex.err("expected one include path"));
                };
                if pattern.contains('$')
                    || Path::new(pattern).components().any(|c| {
                        !matches!(
                            c,
                            std::path::Component::Normal(_) | std::path::Component::CurDir
                        )
                    })
                {
                    report.issue(&node, "dynamic or external include needs review");
                    continue;
                }
                let candidate = self.base.join(pattern);
                if !candidate.starts_with(self.base)
                    || !candidate
                        .parent()
                        .and_then(|path| path.canonicalize().ok())
                        .is_some_and(|p| p.starts_with(self.base))
                {
                    report.issue(&node, "external include needs review");
                    continue;
                }
                let Ok(matches) = files(self.base, pattern) else {
                    report.issue(&node, "include did not resolve");
                    continue;
                };
                for p in matches {
                    // Restrict both glob matches and symbolic links to the supplied tree.
                    if !p
                        .canonicalize()
                        .is_ok_and(|f| f.starts_with(self.base) && f.is_file())
                    {
                        report.issue(&node, "include missing or outside input tree");
                        continue;
                    }
                    nodes.extend(self.file(&p, depth + 1, report)?);
                }
            } else {
                nodes.push(node);
            }
        }
        Ok(nodes)
    }
}

struct Lexer<'a> {
    file: Arc<PathBuf>,
    line: usize,
    input: std::iter::Peekable<std::str::Chars<'a>>,
}

impl Lexer<'_> {
    fn err(&self, why: &str) -> String {
        format!("{}: line {}: {why}", self.file.display(), self.line)
    }
    fn next(&mut self) -> Option<char> {
        let c = self.input.next()?;
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }
    fn statement(&mut self) -> Result<Option<(usize, Vec<String>, char)>, String> {
        let mut args = Vec::new();
        let mut arg = String::new();
        let mut start = None;
        let mut quoted = None;
        let mut token = false;
        while let Some(c) = self.next() {
            if quoted.is_none() && !token && c == '#' {
                while self.next().is_some_and(|c| c != '\n') {}
                continue;
            }
            if quoted.is_none() && (c.is_whitespace() || matches!(c, ';' | '{' | '}')) {
                if token {
                    args.push(std::mem::take(&mut arg));
                    if args.len() > 4096 {
                        return Err(self.err("too many directive arguments"));
                    }
                    token = false;
                }
                if !c.is_whitespace() {
                    return Ok(Some((start.unwrap_or(self.line), args, c)));
                }
                continue;
            }
            start.get_or_insert(self.line);
            token = true;
            if c == '\\' {
                let c = self.next().ok_or_else(|| self.err("unterminated escape"))?;
                match c {
                    'n' => arg.push('\n'),
                    't' => arg.push('\t'),
                    'r' => arg.push('\r'),
                    '\'' | '"' | '\\' | ' ' | ';' | '#' | '{' | '}' => arg.push(c),
                    _ => {
                        arg.push('\\');
                        arg.push(c)
                    }
                }
            } else if quoted == Some(c) {
                quoted = None;
            } else if quoted.is_none() && matches!(c, '\'' | '"') {
                quoted = Some(c);
            } else if c == '$' && self.input.peek() == Some(&'{') {
                self.next();
                arg.push_str("${");
                loop {
                    let c = self
                        .next()
                        .ok_or_else(|| self.err("unterminated variable"))?;
                    arg.push(c);
                    if c == '}' {
                        break;
                    }
                }
            } else {
                arg.push(c);
            }
        }
        if quoted.is_some() || !args.is_empty() || token {
            Err(self.err("unterminated quote, block or directive"))
        } else {
            Ok(None)
        }
    }
}
